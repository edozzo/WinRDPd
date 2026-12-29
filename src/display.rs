//! The monitors: which area they cover, and their resolution.

#![allow(unsafe_code, reason = "display modes are only reachable through FFI")]

use windows::Win32::Graphics::Gdi::{
    CDS_FULLSCREEN, ChangeDisplaySettingsW, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
    DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_MIRRORING_DRIVER, DISPLAY_DEVICEW,
    DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_MODE,
    EnumDisplayDevicesW, EnumDisplaySettingsW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CMONITORS};
use windows::core::{PCWSTR, Result};

/// The largest image that passes between the processes.
pub const PIXEL_LIMIT: usize = 7680 * 4320;
/// More devices than any computer has, to end even if Windows never stops.
const DEVICE_LIMIT: u32 = 256;

/// More modes than any driver offers, to end even if one never stops.
const MODE_LIMIT: u32 = 10_000;

/// A part of the desktop in pixels. The primary monitor starts at 0, so others may be negative.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Returns the width and height of [`area`] without capturing anything.
pub fn size() -> Result<(u32, u32)> {
    area().map(|area| (area.width, area.height))
}

/// What a viewer sees: all monitors, or only the primary one if they are too large together.
pub fn area() -> Result<Area> {
    if has_several_monitors()
        && let Some(area) = surrounding(&monitors())
    {
        return Ok(area);
    }
    let mode = mode(PCWSTR::null(), ENUM_CURRENT_SETTINGS)?;
    Ok(Area {
        x: 0,
        y: 0,
        width: mode.dmPelsWidth,
        height: mode.dmPelsHeight,
    })
}

/// Whether [`area`] covers the whole desktop.
pub fn is_complete() -> bool {
    !has_several_monitors() || surrounding(&monitors()).is_some()
}

fn has_several_monitors() -> bool {
    // SAFETY: the function has no preconditions.
    unsafe { GetSystemMetrics(SM_CMONITORS) > 1 }
}

/// The area of each monitor, in the order of Windows.
pub fn monitors() -> Vec<Area> {
    (0..DEVICE_LIMIT)
        .map_while(|index| {
            let mut device = DISPLAY_DEVICEW {
                cb: size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            // SAFETY: the structure is a live local that declares its size.
            let found = unsafe { EnumDisplayDevicesW(None, index, &mut device, 0) };
            found.as_bool().then_some(device)
        })
        .filter(|device| {
            device
                .StateFlags
                .contains(DISPLAY_DEVICE_ATTACHED_TO_DESKTOP)
                && !device.StateFlags.contains(DISPLAY_DEVICE_MIRRORING_DRIVER)
        })
        .filter_map(|device| {
            let name = PCWSTR(device.DeviceName.as_ptr());
            let mode = mode(name, ENUM_CURRENT_SETTINGS).ok()?;
            // SAFETY: for a display, Windows fills in this part of the union. Any value is valid.
            let position = unsafe { mode.Anonymous1.Anonymous2.dmPosition };
            Some(Area {
                x: position.x,
                y: position.y,
                width: mode.dmPelsWidth,
                height: mode.dmPelsHeight,
            })
        })
        .collect()
}

/// The smallest area with all of these in it, or `None` if it is too large for a viewer.
fn surrounding(monitors: &[Area]) -> Option<Area> {
    let end = |start: i32, length: u32| i64::from(start) + i64::from(length);
    let x = monitors.iter().map(|monitor| monitor.x).min()?;
    let y = monitors.iter().map(|monitor| monitor.y).min()?;
    let right = monitors.iter().map(|area| end(area.x, area.width)).max()?;
    let bottom = monitors.iter().map(|area| end(area.y, area.height)).max()?;
    // The protocol has 16 bits for each side.
    let width = u16::try_from(right - i64::from(x)).ok()?;
    let height = u16::try_from(bottom - i64::from(y)).ok()?;
    (usize::from(width) * usize::from(height) <= PIXEL_LIMIT).then_some(Area {
        x,
        y,
        width: width.into(),
        height: height.into(),
    })
}

/// Changes to the largest resolution that fits into the given size. Windows returns to the old one
/// when this process ends. Several monitors stay as they are, because a change would move the windows
/// on them.
pub fn fit(width: u32, height: u32) -> std::result::Result<(), String> {
    if has_several_monitors() {
        return Ok(());
    }
    let sizes = (0..MODE_LIMIT)
        .map_while(|index| mode(PCWSTR::null(), ENUM_DISPLAY_SETTINGS_MODE(index)).ok())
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

/// Without a name for the primary monitor.
fn mode(name: PCWSTR, index: ENUM_DISPLAY_SETTINGS_MODE) -> Result<DEVMODEW> {
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: the structure is a live local that declares its size. The name is null
    // or terminated.
    unsafe { EnumDisplaySettingsW(name, index, &mut mode) }.ok()?;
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
    fn area_surrounds_all_monitors() {
        let area = |x, y, width, height| Area {
            x,
            y,
            width,
            height,
        };
        let main = area(0, 0, 1920, 1080);
        assert_eq!(surrounding(&[main]), Some(main));
        // One to the left and higher, and one turned upright to the right.
        let monitors = [
            main,
            area(-1280, -200, 1280, 1024),
            area(1920, 0, 1080, 1920),
        ];
        assert_eq!(surrounding(&monitors), Some(area(-1280, -200, 4280, 2120)));
        // Too many pixels, a side that is too long, and values that would overflow.
        assert_eq!(surrounding(&[main, area(7680, 4320, 100, 100)]), None);
        assert_eq!(surrounding(&[area(0, 0, 65_536, 1)]), None);
        assert_eq!(
            surrounding(&[area(i32::MIN, 0, 1, 1), area(i32::MAX, 0, u32::MAX, 1)]),
            None
        );
        assert_eq!(surrounding(&[]), None);
    }

    /// Otherwise the list is only used with several monitors, which a test machine may not have.
    #[test]
    #[ignore = "needs an interactive desktop"]
    fn list_of_monitors_matches_the_desktop() {
        let monitors = monitors();
        // SAFETY: the function has no preconditions.
        let count = unsafe { GetSystemMetrics(SM_CMONITORS) };
        assert_eq!(monitors.len(), count as usize);
        assert_eq!(surrounding(&monitors), Some(area().unwrap()));
        assert!(
            monitors
                .iter()
                .any(|monitor| (monitor.x, monitor.y) == (0, 0))
        );
    }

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
