use std::borrow::Cow;

use gpui_kit::{AssetSource, Result, SharedString};

/// Quay's own assets, falling back to gpui-kit's icons.
pub struct Assets;

/// `(path, bytes)` for every bundled asset.
const FILES: &[(&str, &[u8])] = &[
    (
        "icons/app/quay.svg",
        include_bytes!("../assets/icons/app/quay.svg"),
    ),
    (
        "icons/agents/claude.svg",
        include_bytes!("../assets/icons/agents/claude.svg"),
    ),
    (
        "icons/agents/claude-teams.svg",
        include_bytes!("../assets/icons/agents/claude-teams.svg"),
    ),
    (
        "icons/agents/codex.svg",
        include_bytes!("../assets/icons/agents/codex.svg"),
    ),
    (
        "icons/agents/antigravity.svg",
        include_bytes!("../assets/icons/agents/antigravity.svg"),
    ),
    (
        "icons/agents/shell.svg",
        include_bytes!("../assets/icons/agents/shell.svg"),
    ),
];

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match FILES.iter().find(|(p, _)| *p == path) {
            Some((_, bytes)) => Ok(Some(Cow::Borrowed(bytes))),
            None => gpui_kit::assets::AllAssets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::AllAssets.list(path)?;
        paths.extend(
            FILES
                .iter()
                .map(|(p, _)| *p)
                .filter(|p| p.starts_with(path))
                .map(SharedString::from),
        );
        Ok(paths)
    }
}
