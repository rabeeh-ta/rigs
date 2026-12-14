//! Herdr's look, ported: its palettes (Rigs offers graphite as Dark, paper as
//! Light) plus Dracula,
//! `resolve()` from herdr-app `src/settings.rs` that derives chrome/canvas/popover
//! from a terminal palette, and `palette()` from `defaults/frame/settings/ui.js`
//! that derives the card/control/rail colours its settings pages use.

use gpui::{App, Global, Hsla, Rgba};

#[derive(Clone, Copy)]
pub struct Palette {
    pub name: &'static str,
    pub background: u32,
    pub foreground: u32,
    pub selection: u32,
    pub cursor: Option<u32>,
    pub status: [u32; 3],
    pub ansi: [u32; 16],
}

const DARK_STATUS: [u32; 3] = [0xe5c07b, 0xf0705f, 0x76a8ff];

pub const GRAPHITE: Palette = Palette {
    name: "graphite",
    background: 0x17191d,
    foreground: 0xd2d4d9,
    selection: 0x394454,
    cursor: None,
    status: DARK_STATUS,
    ansi: [
        0x45484f, 0xdc8c95, 0xa6bd91, 0xd8be87, 0x96b2d7, 0xb5a2ce, 0x8cbdc3, 0xd2d4d9, 0x818793, 0xf0a5ad, 0xbad5a2, 0xead2a1, 0xb0cbef,
        0xcbb7e6, 0xa4d5db, 0xf0f0f2,
    ],
};
pub const INK: Palette = Palette {
    name: "ink",
    background: 0x111720,
    foreground: 0xcdd6e4,
    selection: 0x344861,
    cursor: None,
    status: DARK_STATUS,
    ansi: [
        0x414b5a, 0xe58c9a, 0x89c5aa, 0xd9be82, 0x91b6ee, 0xb9a0e2, 0x85c4d0, 0xcdd6e4, 0x7f91a7, 0xf5a5b2, 0xa5dec3, 0xedd39c, 0xaccbfa,
        0xd0b7f4, 0xa0dce5, 0xf0f5fc,
    ],
};
pub const MOSS: Palette = Palette {
    name: "moss",
    background: 0x151c19,
    foreground: 0xcdd7ce,
    selection: 0x354a40,
    cursor: None,
    status: DARK_STATUS,
    ansi: [
        0x435248, 0xdf978d, 0xa0c4a2, 0xd4bc8b, 0x99b9cd, 0xbba4c8, 0x8bbdb5, 0xcdd7ce, 0x82968a, 0xf1afa3, 0xb8dab9, 0xe9d2a5, 0xb1d0e2,
        0xd1bddc, 0xa4d6ca, 0xeff5ee,
    ],
};
pub const PAPER: Palette = Palette {
    name: "paper",
    background: 0xffffff,
    foreground: 0x25272c,
    selection: 0xcfdcf5,
    cursor: Some(0x25272c),
    status: [0x9a6700, 0xc93c2c, 0x2f6fe4],
    ansi: [
        0x25272c, 0xc62a2a, 0x1a7f37, 0x8f5d00, 0x1f62d0, 0x7a45c8, 0x0f6f74, 0x5f6068, 0x7b7e87, 0xd1242f, 0x1f883d, 0x9a6700, 0x0969da,
        0x8250df, 0x1b7c83, 0x111214,
    ],
};

/// Dracula Classic, from the official spec (spec.draculatheme.com and
/// draculatheme.com/spec): standard and ANSI palettes.
pub const DRACULA: Palette = Palette {
    name: "dracula",
    background: 0x282a36,
    foreground: 0xf8f8f2,
    selection: 0x44475a,
    cursor: Some(0xf8f8f2),
    // working = orange, blocked = red, done = purple.
    status: [0xffb86c, 0xff5555, 0xbd93f9],
    ansi: [
        0x21222c, 0xff5555, 0x50fa7b, 0xf1fa8c, 0xbd93f9, 0xff79c6, 0x8be9fd, 0xf8f8f2, 0x6272a4, 0xff6e6e, 0x69ff94, 0xffffa5, 0xd6acff,
        0xff92df, 0xa4ffff, 0xffffff,
    ],
};

/// The themes Settings offers: (stored name, label).
pub const THEMES: [(&str, &str); 3] = [("dark", "Dark"), ("light", "Light"), ("dracula", "Dracula")];

/// Resolves a stored theme name. Herdr's older palette names still load:
/// its dark palettes map to Dark and "paper" to Light.
pub fn preset(name: &str) -> Palette {
    match name {
        "light" | "paper" => PAPER,
        "dracula" => DRACULA,
        "ink" => INK,
        "moss" => MOSS,
        _ => GRAPHITE,
    }
}

/// The stored name for `name`, folding the retired Herdr names.
pub fn canonical(name: &str) -> &'static str {
    match name {
        "light" | "paper" => "light",
        "dracula" => "dracula",
        _ => "dark",
    }
}

fn mix(a: u32, b: u32, t: f32) -> u32 {
    [16, 8, 0].iter().fold(0, |acc, s| {
        let (x, y) = (((a >> s) & 255) as f32, ((b >> s) & 255) as f32);
        acc | (((x * (1.0 - t) + y * t).round() as u32) << s)
    })
}

fn channel_lum(c: u32) -> f32 {
    let lin = |v: u32| {
        let c = v as f32 / 255.0;
        if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * lin((c >> 16) & 255) + 0.7152 * lin((c >> 8) & 255) + 0.0722 * lin(c & 255)
}

fn contrast(a: f32, b: f32) -> f32 {
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn is_light(c: u32) -> bool {
    channel_lum(c) >= 0.179
}

pub fn hex(c: u32) -> Hsla {
    Rgba { r: ((c >> 16) & 255) as f32 / 255.0, g: ((c >> 8) & 255) as f32 / 255.0, b: (c & 255) as f32 / 255.0, a: 1.0 }.into()
}

fn hexa(c: u32, a: f32) -> Hsla {
    let mut h = hex(c);
    h.a = a;
    h
}

/// Every colour Rigs paints with. Names follow Herdr's theme keys; the full
/// palette is kept even where Rigs doesn't use a key yet.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct Theme {
    pub dark: bool,
    // Herdr `resolve()` keys.
    pub background: Hsla,
    pub terminal_foreground: Hsla,
    pub foreground: Hsla,
    pub canvas: Hsla,
    pub chrome: Hsla,
    pub popover: Hsla,
    pub raised: Hsla,
    pub hover: Hsla,
    pub selected: Hsla,
    pub border: Hsla,
    pub input: Hsla,
    pub muted: Hsla,
    pub dim: Hsla,
    /// Herdr chrome `dim` (sidebar section labels, quiet glyphs).
    pub chrome_dim: Hsla,
    pub accent: Hsla,
    pub accent_foreground: Hsla,
    pub solid: Hsla,
    pub solid_foreground: Hsla,
    pub ring: Hsla,
    pub selection: Hsla,
    pub cursor: Hsla,
    pub working: Hsla,
    pub blocked: Hsla,
    pub done: Hsla,
    pub idle: Hsla,
    pub ansi: [Hsla; 16],
    pub ansi_raw: [u32; 16],
    pub background_raw: u32,
    pub terminal_foreground_raw: u32,
    // Settings-page palette (ui.js `palette()`).
    pub rail: Hsla,
    pub card: Hsla,
    pub control: Hsla,
    pub control_hover: Hsla,
    pub subtle_border: Hsla,
    pub nav_active: Hsla,
    pub row_hover: Hsla,
    pub nav_hover: Hsla,
    pub switch_off: Hsla,
    pub switch_off_hover: Hsla,
    pub danger: Hsla,
    pub danger_fill: Hsla,
    pub success: Hsla,
    pub warn: Hsla,
}

impl Global for Theme {}

impl Theme {
    pub fn from_palette(p: &Palette) -> Theme {
        let bg = p.background;
        let light = is_light(bg);
        let fg: u32 = if light { 0x1b1b1e } else { 0xeeeeef };
        let [working, blocked, done] = p.status;
        let (popover, raised, hover, selected, border, input, canvas, chrome) = if light {
            let warm = 0xe8e8e2;
            (hex(bg), hex(mix(bg, 0, 0.035)), hexa(0, 0.047), hexa(0, 0.07), hexa(0, 0.09), hexa(0, 0.149), mix(bg, warm, 0.2), mix(bg, warm, 0.6))
        } else {
            (
                hex(mix(bg, 0xffffff, 0.06)),
                hex(mix(bg, 0xffffff, 0.09)),
                hexa(0xffffff, 0.055),
                hexa(0xffffff, 0.09),
                hexa(0xffffff, 0.094),
                hexa(0xffffff, 0.141),
                mix(bg, 0, 0.16),
                mix(bg, 0, 0.32),
            )
        };

        // ui.js palette(): cards and controls tint the base toward the ink.
        let base = bg;
        let dark = !light;
        let tint_ink: u32 = if contrast(channel_lum(fg), channel_lum(base)) >= 4.5 { fg } else if dark { 0xffffff } else { 0 };
        let tint = |amount: f32| mix(base, tint_ink, amount);
        let card = if dark { tint(0.055) } else { base };
        let canvas_ui = if dark { base } else { tint(0.033) };
        let ink: u32 = if channel_lum(card) < 0.179 { 0xffffff } else { 0 };
        let readable = |color: u32| -> u32 {
            for step in 0..10 {
                let c = if step == 0 { color } else { mix(color, ink, step as f32 / 10.0) };
                let l = channel_lum(c);
                if contrast(l, channel_lum(canvas_ui)) >= 4.5 && contrast(l, channel_lum(card)) >= 4.5 {
                    return c;
                }
            }
            ink
        };
        let muted_raw = mix(bg, fg, if light { 0.66 } else { 0.6 });
        let dim_raw = mix(bg, fg, if light { 0.56 } else { 0.38 });
        let success_raw = if light { p.ansi[2] } else { p.ansi[10] };

        let mut ansi = [Hsla::default(); 16];
        for (i, c) in p.ansi.iter().enumerate() {
            ansi[i] = hex(*c);
        }
        Theme {
            dark,
            background: hex(bg),
            terminal_foreground: hex(p.foreground),
            foreground: hex(readable(fg)),
            canvas: hex(canvas),
            chrome: hex(chrome),
            popover,
            raised,
            hover,
            selected,
            border,
            input,
            muted: hex(readable(muted_raw)),
            dim: hex(readable(tint(if dark { 0.55 } else { 0.61 }))),
            chrome_dim: hex(dim_raw),
            accent: hex(p.ansi[4]),
            accent_foreground: hex(bg),
            solid: hex(fg),
            solid_foreground: hex(if light { 0xffffff } else { mix(bg, 0, 0.28) }),
            ring: hex(mix(bg, fg, 0.7)),
            selection: hex(p.selection),
            cursor: hex(p.cursor.unwrap_or(p.foreground)),
            working: hex(working),
            blocked: hex(blocked),
            done: hex(done),
            idle: hex(mix(bg, fg, 0.38)),
            ansi,
            ansi_raw: p.ansi,
            background_raw: bg,
            terminal_foreground_raw: p.foreground,
            rail: hex(if dark { mix(base, 0, 0.18) } else { mix(tint(0.045), 0xb8ad9b, 0.04) }),
            card: hex(card),
            control: hex(tint(if dark { 0.11 } else { 0.055 })),
            control_hover: hex(tint(if dark { 0.17 } else { 0.095 })),
            subtle_border: hex(tint(if dark { 0.08 } else { 0.10 })),
            nav_active: hex(if dark { tint(0.11) } else { card }),
            row_hover: hex(tint(if dark { 0.085 } else { 0.035 })),
            nav_hover: hex(tint(if dark { 0.065 } else { 0.08 })),
            switch_off: hex(tint(if dark { 0.2 } else { 0.32 })),
            switch_off_hover: hex(tint(if dark { 0.25 } else { 0.37 })),
            danger: hex(readable(blocked)),
            danger_fill: hex(mix(blocked, 0, 0.38)),
            success: hex(readable(success_raw)),
            warn: hex(readable(working)),
        }
    }
}

/// `color` at `alpha` (Herdr writes these as `#rrggbb1a` suffixes).
pub fn alpha(color: Hsla, a: f32) -> Hsla {
    let mut c = color;
    c.a = a;
    c
}

pub const MONO: &str = "JetBrains Mono";
pub const SANS: &str = "Geist";

pub fn install(cx: &mut App, palette_name: &str) {
    let p = preset(palette_name);
    let mut t = Theme::from_palette(&p);
    if p.name == "dracula" {
        t.dracula();
    }
    cx.set_global(t);
    crate::mods::apply_theme(cx);
}

impl Theme {
    /// Dracula's own UI shades instead of the derived ones: the spec's
    /// background variants for surfaces, Comment for quiet text, Purple as
    /// the accent, and the standard Green/Orange/Red for status.
    fn dracula(&mut self) {
        const BG: u32 = 0x282a36;
        const LIGHT: u32 = 0x343746;
        const LIGHTER: u32 = 0x424450;
        const DARK: u32 = 0x21222c;
        const DARKER: u32 = 0x191a21;
        const SELECTION: u32 = 0x44475a;
        const COMMENT: u32 = 0x6272a4;
        const PURPLE: u32 = 0xbd93f9;
        self.chrome = hex(DARK);
        self.canvas = hex(DARKER);
        self.rail = hex(DARK);
        self.popover = hex(LIGHT);
        self.raised = hex(LIGHTER);
        self.card = hex(mix(BG, LIGHT, 0.55));
        self.control = hex(LIGHT);
        self.control_hover = hex(LIGHTER);
        self.subtle_border = hex(mix(BG, SELECTION, 0.55));
        self.nav_active = hex(SELECTION);
        self.nav_hover = hex(LIGHT);
        self.row_hover = hex(mix(BG, LIGHT, 0.8));
        self.selection = hex(SELECTION);
        self.switch_off = hex(SELECTION);
        self.switch_off_hover = hex(mix(SELECTION, COMMENT, 0.3));
        self.chrome_dim = hex(COMMENT);
        // Comment is too faint for small labels on the card; lift it a little.
        self.dim = hex(mix(COMMENT, 0xf8f8f2, 0.22));
        self.muted = hex(mix(COMMENT, 0xf8f8f2, 0.55));
        self.accent = hex(PURPLE);
        self.accent_foreground = hex(BG);
        self.ring = hex(PURPLE);
        self.success = hex(0x50fa7b);
        self.warn = hex(0xffb86c);
        self.danger = hex(0xff5555);
        self.danger_fill = hex(mix(0xff5555, 0, 0.38));
        self.working = hex(0xffb86c);
        self.done = hex(PURPLE);
        self.blocked = hex(0xff5555);
        self.idle = hex(COMMENT);
    }
}
