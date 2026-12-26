//! The resolution of the primary display.

#![allow(unsafe_code, reason = "display modes are only reachable through FFI")]

use windows::Win32::Graphics::Gdi::{
    CDS_FULLSCREEN, ChangeDisplaySettingsW, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_PELSHEIGHT,
    DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_MODE, EnumDisplaySettingsW,
};
use windows::core::Result;

/// More modes than any driver offers, to end even if one never stops.
const MODE_LIMIT: u32 = 10_000;

/// Returns the width and height without capturing anything.
pub fn size() -> Result<(u32, u32)> {
    let mode = mode(ENUM_CURRENT_SETTINGS)?;
    Ok((mode.dmPelsWidth, mode.dmPelsHeight))
}

/// Changes to the largest resolution that fits into the given size. Windows returns to the old one
/// when this process ends.
pub fn fit(width: u32, height: u32) -> std::result::Result<(), String> {
    let sizes = (0..MODE_LIMIT)
        .map_while(|index| mode(ENUM_DISPLAY_SETTINGS_MODE(index)).ok())
        .map(|mode| (mode.dmPelsWidth, mode.dmPelsHeight));
    let Some(best) = best(sizes, (width, height)) else {
        return Err("the display offers no resolution".to_owned());
    };
    if size().is_ok_and(|current| current == best) {
        return Ok(());
    }
    let mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT,
        dmPelsWidth: best.0,
        dmPelsHeight: best.1,
        ..Default::default()
    };
    // SAFETY: the mode is a live local that declares its size. This flag makes it temporary.
    let result = unsafe { ChangeDisplaySettingsW(Some(&mode), CDS_FULLSCREEN) };
    if result == DISP_CHANGE_SUCCESSFUL {
        Ok(())
    } else {
        Err(format!("Windows refused {best:?}: {}", result.0))
    }
}

fn mode(index: ENUM_DISPLAY_SETTINGS_MODE) -> Result<DEVMODEW> {
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: the structure is a live local that declares its size. No name means the
    // primary display.
    unsafe { EnumDisplaySettingsW(None, index, &mut mode) }.ok()?;
    Ok(mode)
}

/// The largest size that fits, or the smallest one if none does.
fn best(
    sizes: impl Iterator<Item = (u32, u32)>,
    (width, height): (u32, u32),
) -> Option<(u32, u32)> {
    let area = |(width, height): (u32, u32)| u64::from(width) * u64::from(height);
    sizes.max_by_key(|size| {
        let fits = size.0 <= width && size.1 <= height;
        let area = area(*size) as i64;
        (fits, if fits { area } else { -area })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn largest_size_that_fits_wins() {
        let sizes = [
            (800, 600),
            (640, 480),
            (1920, 1080),
            (1280, 720),
            (1024, 768),
        ];
        let best = |wanted| best(sizes.into_iter(), wanted);
        assert_eq!(best((1920, 1080)), Some((1920, 1080)));
        assert_eq!(best((1919, 1200)), Some((1280, 720)));
        assert_eq!(best((1024, 768)), Some((1024, 768)));
        assert_eq!(best((1000, 5000)), Some((800, 600)));
        // Too small for all of them, and hostile values.
        assert_eq!(best((200, 200)), Some((640, 480)));
        assert_eq!(best((0, u32::MAX)), Some((640, 480)));
        assert_eq!(best((u32::MAX, u32::MAX)), Some((1920, 1080)));
        assert_eq!(super::best(std::iter::empty(), (1, 1)), None);
    }
}
