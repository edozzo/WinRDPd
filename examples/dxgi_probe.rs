//! Local feasibility probe for DXGI desktop duplication.
//!
//! It opens no network connection, and prints metadata only: captured pixels are
//! inspected in memory, then dropped without being printed or stored.

#[cfg(not(windows))]
fn main() {
    eprintln!("dxgi_probe requires Windows");
    std::process::exit(1);
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    match probe::run() {
        Ok(0) => {
            eprintln!("no output delivered a frame");
            std::process::ExitCode::FAILURE
        }
        Ok(_) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("probe failed: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "Direct3D and DXGI are only reachable through FFI"
)]
mod probe {
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_FLAG, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
        D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice,
        ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
        IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1, IDXGIOutputDuplication,
        IDXGIResource,
    };
    use windows::core::{Error, Interface, Result};

    const FRAME_TIMEOUT_MS: u32 = 250;
    const PROBE_DURATION: Duration = Duration::from_secs(3);
    const BYTES_PER_PIXEL: usize = 4;

    /// Probes every attached output and returns how many delivered a frame.
    pub fn run() -> Result<usize> {
        // SAFETY: the function has no preconditions, and the result is checked.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }?;
        let mut working = 0;

        for adapter_index in 0.. {
            // SAFETY: the factory is a live COM object. Any index is valid input.
            let adapter = match unsafe { factory.EnumAdapters1(adapter_index) } {
                Ok(adapter) => adapter,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => return Err(error),
            };
            // SAFETY: the adapter is a live COM object.
            let description = unsafe { adapter.GetDesc1() }?;
            let name = String::from_utf16_lossy(&description.Description);
            println!("adapter {adapter_index}: {}", name.trim_end_matches('\0'));

            for output_index in 0.. {
                // SAFETY: the adapter is a live COM object. Any index is valid input.
                let output = match unsafe { adapter.EnumOutputs(output_index) } {
                    Ok(output) => output,
                    Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(error) => return Err(error),
                };
                match probe_output(&adapter, &output) {
                    Ok(true) => working += 1,
                    Ok(false) => println!("  output {output_index}: no desktop image"),
                    Err(error) => println!("  output {output_index}: {error}"),
                }
            }
        }
        Ok(working)
    }

    fn probe_output(adapter: &IDXGIAdapter1, output: &IDXGIOutput) -> Result<bool> {
        let (device, context) = create_device(adapter)?;
        let output: IDXGIOutput1 = output.cast()?;
        // SAFETY: the device was created from the adapter that owns this output.
        let duplication = unsafe { output.DuplicateOutput(&device) }?;
        // SAFETY: the duplication interface is live.
        let description = unsafe { duplication.GetDesc() };
        println!(
            "  duplication: {}x{} format={} rotation={} in_system_memory={}",
            description.ModeDesc.Width,
            description.ModeDesc.Height,
            description.ModeDesc.Format.0,
            description.Rotation.0,
            description.DesktopImageInSystemMemory.as_bool()
        );

        let started = Instant::now();
        let (mut images, mut pointer_only, mut timeouts) = (0_u32, 0_u32, 0_u32);
        while started.elapsed() < PROBE_DURATION {
            match capture(&device, &context, &duplication)? {
                Capture::Image(summary) => {
                    if images == 0 {
                        println!("  first image: {summary:?}");
                    }
                    images += 1;
                }
                Capture::PointerOnly => pointer_only += 1,
                Capture::Timeout => timeouts += 1,
            }
        }
        println!("  images={images} pointer_only={pointer_only} timeouts={timeouts}");
        Ok(images > 0)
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

    enum Capture {
        Image(ImageSummary),
        PointerOnly,
        Timeout,
    }

    #[derive(Debug)]
    #[allow(dead_code, reason = "fields are read through Debug")]
    struct ImageSummary {
        width: u32,
        height: u32,
        row_pitch: u32,
        uniform: bool,
    }

    fn capture(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        duplication: &IDXGIOutputDuplication,
    ) -> Result<Capture> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: both out pointers refer to locals that outlive the call.
        let acquired =
            unsafe { duplication.AcquireNextFrame(FRAME_TIMEOUT_MS, &mut info, &mut resource) };
        match acquired {
            Ok(()) => {}
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Capture::Timeout),
            Err(error) => return Err(error),
        }

        // Zero means that only the pointer changed since the previous frame.
        let captured = if info.LastPresentTime == 0 {
            Ok(Capture::PointerOnly)
        } else {
            resource
                .ok_or_else(Error::empty)
                .and_then(|resource| read_image(device, context, &resource))
                .map(Capture::Image)
        };
        // SAFETY: a frame was acquired above and has not been released yet.
        let released = unsafe { duplication.ReleaseFrame() };
        let captured = captured?;
        released?;
        Ok(captured)
    }

    fn read_image(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        resource: &IDXGIResource,
    ) -> Result<ImageSummary> {
        let desktop: ID3D11Texture2D = resource.cast()?;
        let mut description = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the out pointer refers to a local that outlives the call.
        unsafe { desktop.GetDesc(&mut description) };
        // The length computed below assumes four bytes per pixel.
        if description.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(windows::Win32::Graphics::Dxgi::DXGI_ERROR_UNSUPPORTED.into());
        }
        description.Usage = D3D11_USAGE_STAGING;
        description.BindFlags = 0;
        description.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        description.MiscFlags = 0;

        let mut staging = None;
        // SAFETY: the description is initialized and the out pointer is a live local.
        unsafe { device.CreateTexture2D(&description, None, Some(&mut staging)) }?;
        let staging = staging.ok_or_else(Error::empty)?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: both textures belong to this device and share size and format. The
        // staging texture allows CPU reads.
        unsafe {
            context.CopyResource(&staging, &desktop);
            context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }?;

        let uniform = mapped_len(description.Width, description.Height, mapped.RowPitch)
            .filter(|_| !mapped.pData.is_null())
            .map(|length| {
                // SAFETY: a successful Map exposes `Height` rows spaced by `RowPitch`, and
                // `length` stops at the last pixel. The slice is dropped before Unmap.
                let pixels =
                    unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), length) };
                is_uniform(pixels, description.Width, mapped.RowPitch)
            });
        // SAFETY: the subresource was mapped above and no borrow of it remains.
        unsafe { context.Unmap(&staging, 0) };

        Ok(ImageSummary {
            width: description.Width,
            height: description.Height,
            row_pitch: mapped.RowPitch,
            uniform: uniform.ok_or_else(Error::empty)?,
        })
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

    /// Whether every pixel is equal, ignoring row padding. A uniform image usually
    /// means a blank capture.
    fn is_uniform(pixels: &[u8], width: u32, row_pitch: u32) -> bool {
        let row_length = width as usize * BYTES_PER_PIXEL;
        let first = pixels.get(..BYTES_PER_PIXEL);
        pixels
            .chunks(row_pitch as usize)
            .flat_map(|row| row[..row_length].as_chunks::<BYTES_PER_PIXEL>().0)
            .all(|pixel| Some(pixel.as_slice()) == first)
    }

    #[cfg(test)]
    mod tests {
        use super::{is_uniform, mapped_len};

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
        fn is_uniform_ignores_row_padding() {
            // Two rows of one pixel, with four bytes of padding after the first.
            let pixels = [1, 1, 1, 1, 9, 9, 9, 9, 1, 1, 1, 1];
            assert!(is_uniform(&pixels, 1, 8));
            assert!(!is_uniform(&[1, 1, 1, 1, 2, 2, 2, 2], 2, 8));
        }
    }
}
