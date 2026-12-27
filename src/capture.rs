//! Images of the desktop, through DXGI desktop duplication.
//!
//! With several monitors it only tells when something changed. GDI then copies all of them at once,
//! whatever their rotation and graphics adapter.

#![allow(
    unsafe_code,
    reason = "Direct3D and DXGI are only reachable through FFI"
)]

use std::cell::{Cell, RefCell};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_FLAG, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, HBITMAP, HDC, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::core::{Error, Interface, Result};

use crate::display::{self, Area};
use crate::log::log;
use crate::pointer::{Pointer, Shape, Source};

pub const BYTES_PER_PIXEL: usize = 4;

/// Also bounds how long a capture outlives its viewer.
const FRAME_TIMEOUT_MS: u32 = 250;
/// For each of several monitors, which wait one after the other.
const SHORT_TIMEOUT_MS: u32 = 15;
/// How often to copy the picture when a monitor does not report its changes.
const BLIND_INTERVAL: Duration = Duration::from_millis(500);
/// At most 20 images per second, to leave the processor to the local user.
pub const FRAME_INTERVAL: Duration = Duration::from_millis(50);

/// Blue, green, red and an unused byte for each pixel, without padding between rows.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// What a viewer gets.
pub enum Update {
    Image(Frame),
    Pointer(Pointer),
}

/// Copies the visible area once, through GDI.
///
/// Desktop duplication delivers nothing until the screen changes, so a still screen needs this.
pub fn snapshot() -> Result<Frame> {
    let area = display::area()?;
    // Otherwise GDI counts in scaled pixels when the user enlarged the text.
    // SAFETY: the function has no preconditions, and affects only this thread.
    let previous =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let frame = snapshot_of(area);
    // SAFETY: as above. The call fails without harm if the first one did.
    unsafe { SetThreadDpiAwarenessContext(previous) };
    frame
}

fn snapshot_of(area: Area) -> Result<Frame> {
    let Area { width, height, .. } = area;
    // SAFETY: no window means the whole screen. The result is checked below.
    let screen = unsafe { GetDC(None) };
    if screen.is_invalid() {
        return Err(Error::from_thread());
    }
    // SAFETY: the device context is valid. Failures give null handles, which copy() reports.
    let (memory, bitmap) = unsafe {
        (
            CreateCompatibleDC(Some(screen)),
            CreateCompatibleBitmap(screen, width as i32, height as i32),
        )
    };
    let frame = copy(screen, memory, bitmap, area);
    // SAFETY: these are the only uses of the handles after copy() returned, which left no
    // object selected. Null handles are refused without harm.
    unsafe {
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(memory);
        ReleaseDC(None, screen);
    }
    frame
}

fn copy(screen: HDC, memory: HDC, bitmap: HBITMAP, area: Area) -> Result<Frame> {
    let Area { width, height, .. } = area;
    // SAFETY: the handles are valid or null, and the call fails for null ones.
    let previous = unsafe { SelectObject(memory, bitmap.into()) };
    if previous.is_invalid() {
        return Err(Error::from_thread());
    }
    let (columns, rows) = (width as i32, height as i32);
    // SAFETY: both device contexts are valid.
    let copied = unsafe {
        let copied = BitBlt(
            memory,
            0,
            0,
            columns,
            rows,
            Some(screen),
            area.x,
            area.y,
            SRCCOPY | CAPTUREBLT,
        );
        SelectObject(memory, previous);
        copied
    };
    copied?;

    let length = mapped_len(width, height, width.saturating_mul(BYTES_PER_PIXEL as u32));
    let mut pixels = vec![0; length.ok_or_else(Error::empty)?];
    let mut format = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: columns,
            // Negative means that the first row is the top one.
            biHeight: -rows,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: the bitmap is not selected any more. The buffer holds `rows` rows of 32 bit
    // pixels, which need no padding.
    let read = unsafe {
        GetDIBits(
            memory,
            bitmap,
            0,
            height,
            Some(pixels.as_mut_ptr().cast()),
            &mut format,
            DIB_RGB_COLORS,
        )
    };
    if read != rows {
        return Err(Error::from_thread());
    }
    Ok(Frame {
        width,
        height,
        pixels,
    })
}

/// Captures on a new thread until the receiver is dropped or Windows refuses.
///
/// Windows withdraws access on lock, on the secure desktop and on display changes. All of
/// them close the channel, and the caller must not start again for the same viewer.
pub fn start() -> mpsc::Receiver<Update> {
    // With one slot a slow viewer delays the capture instead of filling memory.
    let (updates, receiver) = mpsc::channel(1);
    thread::spawn(move || {
        if let Err(error) = capture_until_closed(&updates) {
            log(&format!("capture ended: {error}"));
        }
    });
    receiver
}

fn capture_until_closed(updates: &mpsc::Sender<Update>) -> Result<()> {
    let duplicator = Duplicator::new()?;
    // An error means that the viewer left, which the loop condition detects.
    let _ = updates.blocking_send(Update::Image(snapshot()?));
    while !updates.is_closed() {
        let changes = duplicator.next()?;
        if let Some(pointer) = changes.pointer {
            let _ = updates.blocking_send(Update::Pointer(pointer));
        }
        if let Some(frame) = changes.image {
            let _ = updates.blocking_send(Update::Image(frame));
            thread::sleep(FRAME_INTERVAL);
        }
    }
    Ok(())
}

/// What changed since the last look.
#[derive(Default)]
pub struct Changes {
    pub image: Option<Frame>,
    pub pointer: Option<Pointer>,
}

pub struct Duplicator {
    outputs: Vec<Output>,
    /// Whether the images of the only output show everything there is to see, as it is seen.
    is_only: bool,
    /// When the picture was last copied, if a monitor does not report its changes.
    blind_since: Option<Cell<Instant>>,
    pointers: RefCell<Pointers>,
}

impl Duplicator {
    /// Watches all monitors.
    pub fn new() -> Result<Self> {
        // SAFETY: the function has no preconditions, and the result is checked.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }?;
        let mut found = Vec::new();
        // SAFETY: the factory and the adapters are live COM objects. Any index is valid input.
        for adapter in (0..).map_while(|index| unsafe { factory.EnumAdapters1(index) }.ok()) {
            // SAFETY: as above.
            for output in (0..).map_while(|index| unsafe { adapter.EnumOutputs(index) }.ok()) {
                // SAFETY: the output is a live COM object.
                if unsafe { output.GetDesc() }?.AttachedToDesktop.as_bool() {
                    found.push((adapter.clone(), output.cast()?));
                }
            }
        }
        let is_only = found.len() == 1;
        let mut outputs = Vec::new();
        let mut blind_since = None;
        for (adapter, output) in found {
            match Output::new(&adapter, &output) {
                Ok(output) => outputs.push(output),
                Err(error) if error.code() == DXGI_ERROR_UNSUPPORTED && !is_only => {
                    log("Windows does not report the changes of one monitor");
                    blind_since = Some(Cell::new(Instant::now()));
                }
                Err(error) => return Err(error),
            }
        }
        if outputs.is_empty() {
            return Err(DXGI_ERROR_NOT_FOUND.into());
        }
        // GDI turns the picture, which the images of the output are not.
        let is_only = is_only && !outputs.iter().any(Output::is_rotated);
        let pointers = RefCell::new(Pointers::new(outputs.len()));
        Ok(Self {
            outputs,
            is_only,
            blind_since,
            pointers,
        })
    }

    /// Waits briefly for a change.
    pub fn next(&self) -> Result<Changes> {
        let mut changes = Changes::default();
        let mut has_new_image = false;
        for (index, output) in self.outputs.iter().enumerate() {
            let (image, pointer) = if self.is_only {
                output.next(FRAME_TIMEOUT_MS, |resource| output.image(resource))?
            } else {
                output.next(SHORT_TIMEOUT_MS, |_| Ok(None))?
            };
            if let Some(image) = image {
                has_new_image = true;
                changes.image = image;
            }
            if let Some(change) = pointer {
                // The last one counts, because the pointer arrives where it is shown.
                let pointer = self.pointers.borrow_mut().update(index, change);
                changes.pointer = pointer.or(changes.pointer);
            }
        }
        let is_overdue = |since: &Cell<Instant>| since.get().elapsed() >= BLIND_INTERVAL;
        has_new_image |= self.blind_since.as_ref().is_some_and(is_overdue);
        if has_new_image && changes.image.is_none() {
            changes.image = Some(snapshot()?);
            if let Some(since) = &self.blind_since {
                since.set(Instant::now());
            }
        }
        Ok(changes)
    }
}

/// What one monitor reported about the pointer.
struct PointerChange {
    is_visible: bool,
    /// The inner value is `None` for a shape that clients could not show.
    shape: Option<Option<Shape>>,
}

/// Combines what all monitors report. The pointer is visible on at most one of them.
struct Pointers {
    /// Windows reports a shape only once, also when the pointer is hidden in between.
    shape: Option<Shape>,
    /// For each monitor, or `None` before its first report.
    visible: Vec<Option<bool>>,
}

impl Pointers {
    fn new(monitors: usize) -> Self {
        Self {
            shape: None,
            visible: vec![None; monitors],
        }
    }

    /// Returns the pointer if its shape or visibility changed.
    fn update(&mut self, monitor: usize, change: PointerChange) -> Option<Pointer> {
        let has_new_shape = change.shape.is_some();
        if let Some(shape) = change.shape {
            self.shape = shape;
        }
        let before = self.visible[monitor].replace(change.is_visible);
        if change.is_visible {
            let is_news = has_new_shape || before != Some(true);
            is_news.then(|| self.shape.clone().map(Pointer::Shape))?
        } else {
            // It may have moved to another monitor, which reported first.
            let is_elsewhere = self.visible.contains(&Some(true));
            (before != Some(false) && !is_elsewhere).then_some(Pointer::Hidden)
        }
    }
}

/// One monitor.
struct Output {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    /// Until the first image, which Windows may deliver blank.
    is_new: Cell<bool>,
}

impl Output {
    fn new(adapter: &IDXGIAdapter1, output: &IDXGIOutput1) -> Result<Self> {
        let (device, context) = create_device(adapter)?;
        // SAFETY: the device was created from the adapter that owns this output.
        let duplication = unsafe { output.DuplicateOutput(&device) }?;
        Ok(Self {
            device,
            context,
            duplication,
            is_new: Cell::new(true),
        })
    }

    fn is_rotated(&self) -> bool {
        // SAFETY: the duplication interface is live.
        let rotation = unsafe { self.duplication.GetDesc() }.Rotation;
        ![DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED].contains(&rotation)
    }

    /// Waits for a change, and passes a new image to the function. Without a new image the first
    /// part of the result is `None`.
    fn next<T>(
        &self,
        timeout: u32,
        read: impl FnOnce(&IDXGIResource) -> Result<T>,
    ) -> Result<(Option<T>, Option<PointerChange>)> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: both out pointers refer to locals that outlive the call.
        let acquired = unsafe {
            self.duplication
                .AcquireNextFrame(timeout, &mut info, &mut resource)
        };
        match acquired {
            Ok(()) => {}
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok((None, None)),
            Err(error) => return Err(error),
        }
        let image = if info.LastPresentTime == 0 {
            Ok(None)
        } else {
            resource
                .ok_or_else(Error::empty)
                .and_then(|resource| read(&resource))
                .map(Some)
        };
        let pointer = self.pointer(&info);
        // SAFETY: a frame was acquired above and has not been released yet.
        let released = unsafe { self.duplication.ReleaseFrame() };
        let result = (image?, pointer?);
        released?;
        Ok(result)
    }

    /// Returns nothing if the image is blank only because it is the first one.
    fn image(&self, resource: &IDXGIResource) -> Result<Option<Frame>> {
        let frame = self.read(resource)?;
        let is_blank = self.is_new.replace(false) && is_uniform(&frame);
        Ok((!is_blank).then_some(frame))
    }

    /// Needs an acquired frame.
    fn pointer(&self, info: &DXGI_OUTDUPL_FRAME_INFO) -> Result<Option<PointerChange>> {
        // Otherwise the frame tells nothing about the pointer.
        if info.LastMouseUpdateTime == 0 {
            return Ok(None);
        }
        let shape = match info.PointerShapeBufferSize {
            0 => None,
            size => Some(self.read_shape(size)?),
        };
        Ok(Some(PointerChange {
            is_visible: info.PointerPosition.Visible.as_bool(),
            shape,
        }))
    }

    /// Returns `None` for a shape that clients could not show.
    fn read_shape(&self, size: u32) -> Result<Option<Shape>> {
        let mut bytes = vec![0_u8; size as usize];
        let mut required = 0;
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        // SAFETY: the buffer is writable for `size` bytes and the out pointers are live locals.
        unsafe {
            self.duplication.GetFramePointerShape(
                size,
                bytes.as_mut_ptr().cast(),
                &mut required,
                &mut info,
            )
        }?;
        let side = |length: u32| u16::try_from(length).ok();
        let hot = |place: i32| u16::try_from(place).ok();
        let source = || {
            Some(Source {
                width: side(info.Width)?,
                height: side(info.Height)?,
                hot: (hot(info.HotSpot.x)?, hot(info.HotSpot.y)?),
                pitch: info.Pitch as usize,
                bytes: &bytes,
            })
        };
        let kind = info.Type as i32;
        Ok(source().and_then(|source| {
            if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 {
                Shape::from_alpha(&source)
            } else if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 {
                Shape::from_masked_color(&source)
            } else if kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 {
                Shape::from_monochrome(&source)
            } else {
                None
            }
        }))
    }

    fn read(&self, resource: &IDXGIResource) -> Result<Frame> {
        let desktop: ID3D11Texture2D = resource.cast()?;
        let mut description = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the out pointer refers to a local that outlives the call.
        unsafe { desktop.GetDesc(&mut description) };
        // The lengths computed below assume four bytes per pixel.
        if description.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(DXGI_ERROR_UNSUPPORTED.into());
        }
        description.Usage = D3D11_USAGE_STAGING;
        description.BindFlags = 0;
        description.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        description.MiscFlags = 0;

        let mut staging = None;
        // SAFETY: the description is initialized and the out pointer is a live local.
        unsafe {
            self.device
                .CreateTexture2D(&description, None, Some(&mut staging))
        }?;
        let staging = staging.ok_or_else(Error::empty)?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: both textures belong to this device and share size and format. The
        // staging texture allows CPU reads.
        unsafe {
            self.context.CopyResource(&staging, &desktop);
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }?;

        let (width, height) = (description.Width, description.Height);
        let pixels = mapped_len(width, height, mapped.RowPitch)
            .filter(|_| !mapped.pData.is_null())
            .map(|length| {
                // SAFETY: a successful Map exposes `height` rows spaced by `RowPitch`, and
                // `length` stops at the last pixel. The slice is dropped before Unmap.
                let mapped_rows =
                    unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), length) };
                without_padding(mapped_rows, width, mapped.RowPitch)
            });
        // SAFETY: the subresource was mapped above and no borrow of it remains.
        unsafe { self.context.Unmap(&staging, 0) };

        Ok(Frame {
            width,
            height,
            pixels: pixels.ok_or_else(Error::empty)?,
        })
    }
}

fn is_uniform(frame: &Frame) -> bool {
    let mut pixels = frame.pixels.chunks(BYTES_PER_PIXEL);
    let first = pixels.next();
    pixels.all(|pixel| Some(pixel) == first)
}

fn create_device(adapter: &IDXGIAdapter1) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    // SAFETY: the out pointers refer to locals that outlive the call. An explicit
    // adapter requires D3D_DRIVER_TYPE_UNKNOWN and no software module.
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }?;
    device.zip(context).ok_or_else(Error::empty)
}

/// Bytes from the first pixel to the end of the last one, or `None` when the
/// geometry is empty, inconsistent or overflows.
fn mapped_len(width: u32, height: u32, row_pitch: u32) -> Option<usize> {
    let row = usize::try_from(width).ok()?.checked_mul(BYTES_PER_PIXEL)?;
    let pitch = usize::try_from(row_pitch).ok()?;
    let full_rows = usize::try_from(height).ok()?.checked_sub(1)?;
    if row == 0 || pitch < row {
        return None;
    }
    pitch.checked_mul(full_rows)?.checked_add(row)
}

/// Copies the rows of a buffer whose geometry [`mapped_len`] accepted.
fn without_padding(rows: &[u8], width: u32, row_pitch: u32) -> Vec<u8> {
    let row_length = width as usize * BYTES_PER_PIXEL;
    let mut pixels = Vec::with_capacity(rows.len());
    for row in rows.chunks(row_pitch as usize) {
        pixels.extend_from_slice(&row[..row_length]);
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{self, Action};

    #[test]
    fn mapped_len_excludes_padding_after_the_last_row() {
        assert_eq!(mapped_len(2, 3, 16), Some(40));
    }

    #[test]
    fn mapped_len_rejects_invalid_geometry() {
        assert_eq!(mapped_len(0, 3, 16), None);
        assert_eq!(mapped_len(2, 0, 16), None);
        assert_eq!(mapped_len(5, 3, 16), None);
    }

    #[test]
    fn row_padding_is_removed() {
        // Two rows of one pixel, with four bytes of padding after the first.
        let rows = [1, 2, 3, 4, 9, 9, 9, 9, 5, 6, 7, 8];
        assert_eq!(without_padding(&rows, 1, 8), [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn pointer_follows_from_one_monitor_to_the_other() {
        use crate::pointer::Pixels;
        let shape = |hot| Shape::new(2, 1, (hot, 0), Pixels::Alpha(vec![0; 8]));
        let change = |is_visible, shape| PointerChange { is_visible, shape };
        let shown = |hot| shape(hot).map(Pointer::Shape);
        let mut pointers = Pointers::new(2);
        assert_eq!(pointers.update(0, change(true, Some(shape(0)))), shown(0));
        // It only moved.
        assert_eq!(pointers.update(0, change(true, None)), None);
        // The monitor that it reaches may report before the one that it leaves, or after it.
        assert_eq!(pointers.update(1, change(true, None)), shown(0));
        assert_eq!(pointers.update(0, change(false, None)), None);
        assert_eq!(
            pointers.update(1, change(false, None)),
            Some(Pointer::Hidden)
        );
        assert_eq!(pointers.update(0, change(true, None)), shown(0));
        assert_eq!(pointers.update(0, change(true, Some(shape(1)))), shown(1));
        assert_eq!(
            pointers.update(0, change(false, None)),
            Some(Pointer::Hidden)
        );
        assert_eq!(pointers.update(0, change(false, None)), None);
        // A shape that clients could not show.
        assert_eq!(pointers.update(0, change(true, Some(None))), None);
    }

    /// Copies the right half, as if it was a monitor of its own.
    #[test]
    #[ignore = "needs an unlocked interactive desktop where nothing moves"]
    fn snapshot_can_start_anywhere() {
        let whole = display::area().unwrap();
        let half = whole.width / 2;
        let part = Area {
            x: whole.x + half as i32,
            width: whole.width - half,
            ..whole
        };
        let (whole, part) = (snapshot_of(whole).unwrap(), snapshot_of(part).unwrap());
        let rows = whole.pixels.chunks(whole.width as usize * BYTES_PER_PIXEL);
        let right: Vec<_> = rows
            .flat_map(|row| &row[half as usize * BYTES_PER_PIXEL..])
            .copied()
            .collect();
        assert!(right == part.pixels);
        assert!(!is_uniform(&part), "blank image");
    }

    /// Treats the only monitor as one of several, whose picture GDI copies.
    #[test]
    #[ignore = "needs an unlocked interactive desktop"]
    fn several_monitors_are_copied_as_one_picture() {
        let mut duplicator = Duplicator::new().unwrap();
        duplicator.is_only = false;
        let wait = |duplicator: &Duplicator| {
            let start = Instant::now();
            while start.elapsed() < 4 * BLIND_INTERVAL {
                if let Some(frame) = duplicator.next().unwrap().image {
                    return Some(frame);
                }
            }
            None
        };
        let is_whole = |frame: Frame| {
            assert_eq!((frame.width, frame.height), display::size().unwrap());
            assert!(!is_uniform(&frame), "blank image");
        };
        is_whole(wait(&duplicator).expect("no first image"));

        // As if no monitor reported its changes.
        duplicator.outputs.clear();
        assert!(wait(&duplicator).is_none());
        duplicator.blind_since = Some(Cell::new(Instant::now()));
        is_whole(wait(&duplicator).expect("the picture stands still"));
        assert!(duplicator.next().unwrap().image.is_none(), "too early");
    }

    /// Needs an unlocked desktop, which a build machine may not have. Pixels are not printed.
    #[test]
    #[ignore = "needs an unlocked interactive desktop and moves the mouse"]
    fn first_frame_shows_the_whole_display() {
        let (width, height) = display::size().unwrap();
        let mut updates = start();
        let Some(Update::Image(frame)) = updates.blocking_recv() else {
            panic!("no image")
        };
        assert_eq!((frame.width, frame.height), (width, height));
        assert_eq!(frame.pixels.len(), width as usize * height as usize * 4);
        assert!(
            frame
                .pixels
                .chunks(4)
                .any(|pixel| pixel != &frame.pixels[..4]),
            "blank image"
        );
        // Windows shows no pointer until somebody moves the mouse, and then describes it to every new
        // capture.
        input::send(&[Action::MoveBy(1, 0), Action::MoveBy(-1, 0)]);
        let has_shape = std::iter::from_fn(|| updates.blocking_recv())
            .take(20)
            .any(|update| matches!(update, Update::Pointer(_)));
        assert!(has_shape, "no pointer");
    }
}
