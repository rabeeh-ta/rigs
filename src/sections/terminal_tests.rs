//! Key encoding checks, plus an ignored end-to-end check against a real host:
//! `RIGS_TERM_HOST=oracle-vm RIGS_TERM_USER=ubuntu cargo test terminal -- --ignored --nocapture`
//! (runs only `stty size`, `echo` and `exit`).

use super::keys;
use super::pty::{self, Listener, Pty};
use alacritty_terminal::event::Event;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Point};
use alacritty_terminal::term::TermMode;
use gpui::{Keystroke, Modifiers};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

fn ks(key: &'static str, ch: Option<&str>, m: Modifiers) -> Keystroke {
    let mut k = Keystroke::parse(key).unwrap();
    k.key_char = ch.map(str::to_owned);
    k.modifiers = m;
    k
}

#[test]
fn encodes_keys() {
    let none = Modifiers::default();
    let ctrl = Modifiers { control: true, ..Default::default() };
    let alt = Modifiers { alt: true, ..Default::default() };
    let shift = Modifiers { shift: true, ..Default::default() };
    let m = TermMode::empty();
    assert_eq!(keys::encode(&ks("a", Some("a"), none), m).unwrap(), b"a");
    assert_eq!(keys::encode(&ks("c", None, ctrl), m).unwrap(), b"\x03");
    assert_eq!(keys::encode(&ks("up", None, none), m).unwrap(), b"\x1b[A");
    assert_eq!(keys::encode(&ks("up", None, none), TermMode::APP_CURSOR).unwrap(), b"\x1bOA");
    assert_eq!(keys::encode(&ks("left", None, ctrl), m).unwrap(), b"\x1b[1;5D");
    assert_eq!(keys::encode(&ks("b", Some("∫"), alt), m).unwrap(), b"\x1bb");
    assert_eq!(keys::encode(&ks("b", Some("b"), alt), m).unwrap(), b"\x1bb");
    assert_eq!(keys::encode(&ks("tab", Some("\t"), shift), m).unwrap(), b"\x1b[Z");
    assert_eq!(keys::encode(&ks("backspace", None, none), m).unwrap(), b"\x7f");
    assert_eq!(keys::encode(&ks("enter", Some("\n"), none), m).unwrap(), b"\r");
    assert_eq!(keys::encode(&ks("f1", None, none), m).unwrap(), b"\x1bOP");
    assert_eq!(keys::encode(&ks("f5", None, none), m).unwrap(), b"\x1b[15~");
    assert_eq!(keys::encode(&ks("pageup", None, shift), m).unwrap(), b"\x1b[5;2~");
    assert_eq!(keys::encode(&ks("[", None, ctrl), m).unwrap(), b"\x1b");
    assert!(keys::encode(&ks("c", None, Modifiers { platform: true, ..Default::default() }), m).is_none());
    assert_eq!(keys::paste_bytes("a\nb", TermMode::BRACKETED_PASTE), b"\x1b[200~a\rb\x1b[201~");
}

#[test]
#[ignore]
fn live_shell_over_master() {
    let host = std::env::var("RIGS_TERM_HOST").unwrap_or_else(|_| "oracle-vm".into());
    let user = std::env::var("RIGS_TERM_USER").unwrap_or_else(|_| "ubuntu".into());
    let mut server = crate::store::Server::new();
    server.name = host.clone();
    server.host = host;
    server.user = user;
    let session = crate::ssh::Session::connect(server).expect("connect");
    let (tx, rx) = async_channel::unbounded();
    let listener = Listener { tab: 1, current: Arc::new(AtomicU64::new(0)), fixed: None, tx };
    let term = pty::new_term(listener.clone(), 100, 30, 1000);
    let p = Pty::spawn(&session, term.clone(), listener, pty::window_size(100, 30, 8., 17.)).expect("spawn");
    std::thread::sleep(Duration::from_secs(3));
    p.write(b"stty size; echo TERM=$TERM; exit\r".to_vec());
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut exited = false;
    while Instant::now() < deadline && !exited {
        while let Ok((_, _, ev)) = rx.try_recv() {
            if matches!(ev, Event::Exit) {
                exited = true;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let t = term.lock();
    let g = t.grid();
    let text = t.bounds_to_string(Point::new(g.topmost_line(), Column(0)), Point::new(g.bottommost_line(), g.last_column()));
    let text: Vec<&str> = text.lines().map(str::trim_end).filter(|l| !l.is_empty()).collect();
    println!("{}", text.join("\n"));
    assert!(exited, "shell did not exit");
    assert!(text.iter().any(|l| l.trim() == "30 100"), "pty size not passed");
    assert!(text.iter().any(|l| l.contains("TERM=xterm-256color")));
}

/// Which keys the key-down path sends, and which it leaves for the input handler.
#[test]
fn splits_key_down_from_text_input() {
    let none = Modifiers::default();
    let ctrl = Modifiers { control: true, ..Default::default() };
    let shift = Modifiers { shift: true, ..Default::default() };
    let cmd = Modifiers { platform: true, ..Default::default() };
    let m = TermMode::empty();
    // Plain text comes through the input handler only.
    for (key, ch, mods) in [("a", "a", none), ("a", "A", shift), ("1", "!", shift), ("space", " ", none), ("e", "é", none)] {
        let k = ks(key, Some(ch), mods);
        assert!(keys::is_text_input(&k), "{key} {ch}");
        assert!(keys::key_down_bytes(&k, m).is_none(), "{key} {ch} would be sent twice");
    }
    // Control, special keys and Cmd stay on key-down (Cmd returns None for the shortcuts).
    assert_eq!(keys::key_down_bytes(&ks("c", None, ctrl), m).unwrap(), b"\x03");
    assert_eq!(keys::key_down_bytes(&ks("space", Some(" "), ctrl), m).unwrap(), b"\x00");
    assert_eq!(keys::key_down_bytes(&ks("enter", Some("\n"), none), m).unwrap(), b"\r");
    assert_eq!(keys::key_down_bytes(&ks("tab", Some("\t"), none), m).unwrap(), b"\t");
    assert_eq!(keys::key_down_bytes(&ks("backspace", None, none), m).unwrap(), b"\x7f");
    assert_eq!(keys::key_down_bytes(&ks("escape", None, none), m).unwrap(), b"\x1b");
    assert_eq!(keys::key_down_bytes(&ks("up", None, none), m).unwrap(), b"\x1b[A");
    assert_eq!(keys::key_down_bytes(&ks("f2", None, none), m).unwrap(), b"\x1bOQ");
    assert!(!keys::is_text_input(&ks("v", None, cmd)));
    assert!(keys::key_down_bytes(&ks("v", None, cmd), m).is_none());
    // Text from IME/dictation: newlines become carriage returns.
    assert_eq!(keys::text_bytes("é"), "é".as_bytes());
    assert_eq!(keys::text_bytes("a\nb\r\nc"), b"a\rb\rc");
}

/// Left Option is Meta (ESC + key); Right Option types the layout's character.
#[cfg(target_os = "macos")]
#[test]
fn option_sides() {
    let m = TermMode::empty();
    let mut left = ks("b", Some("∫"), Modifiers { alt: true, ..Default::default() });
    left.option_side = Some(gpui::OptionSide::Left);
    assert!(!keys::is_text_input(&left));
    assert_eq!(keys::key_down_bytes(&left, m).unwrap(), b"\x1bb");
    let mut right = ks("3", Some("#"), Modifiers { alt: true, ..Default::default() });
    right.option_side = Some(gpui::OptionSide::Right);
    assert!(keys::is_text_input(&right));
    assert!(keys::key_down_bytes(&right, m).is_none());
}
