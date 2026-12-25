use super::*;
use std::sync::{Arc, LazyLock};

pub(super) const NAME: &str = "Modu AI Harness";

pub(super) fn logo(dark: bool) -> Arc<Image> {
    // 窗口内沿用黑白主题素材；蓝色矢量图仅用于 Dock/Finder 图标。
    static LIGHT: LazyLock<Arc<Image>> = LazyLock::new(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../assets/brand/logo-light.png").to_vec(),
        ))
    });
    static DARK: LazyLock<Arc<Image>> = LazyLock::new(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../assets/brand/logo-dark.png").to_vec(),
        ))
    });
    if dark { DARK.clone() } else { LIGHT.clone() }
}
