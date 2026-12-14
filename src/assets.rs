use gpui::{AssetSource, Result, SharedString};
use std::borrow::Cow;

include!(concat!(env!("OUT_DIR"), "/icons.rs"));

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == "brand/icon.png" {
            return Ok(Some(Cow::Borrowed(include_bytes!("../assets/brand-64.png"))));
        }
        if let Some(b) = ICONS.iter().find(|(p, _)| *p == path).map(|(_, b)| Cow::Borrowed(*b)) {
            return Ok(Some(b));
        }
        // A mod's own images and icons: `mods/<name>/<file>`, read from the mods folder.
        if path.starts_with("mods/") {
            return herdr_shell::AppAssets::new(crate::store::dir()).load(path);
        }
        Ok(None)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        Ok(ICONS.iter().filter(|(p, _)| p.starts_with(path)).map(|(p, _)| SharedString::from(*p)).collect())
    }
}

pub fn has_icon(name: &str) -> bool {
    let path = format!("icons/{name}.svg");
    ICONS.iter().any(|(p, _)| *p == path)
}

pub static FONTS: &[&[u8]] = &[
    include_bytes!("../assets/fonts/Geist.ttf"),
    include_bytes!("../assets/fonts/JetBrainsMono-Variable.ttf"),
    include_bytes!("../assets/fonts/JetBrainsMono-Italic-Variable.ttf"),
];
