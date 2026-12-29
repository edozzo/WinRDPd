//! What the session of this process plays, recorded from the default output device.

#![allow(unsafe_code, reason = "the audio engine is only reachable through FFI")]

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient,
    IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, eConsole,
    eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::core::Result;

use crate::log::log;

// Every client can play this.
pub const SAMPLES_PER_SECOND: u32 = 44_100;
pub const CHANNELS: u16 = 2;
pub const BITS_PER_SAMPLE: u16 = 16;
/// The bytes that belong to one moment.
pub const FRAME: usize = CHANNELS as usize * BITS_PER_SAMPLE as usize / 8;

/// About 40 milliseconds, a compromise between delay and overhead.
const BLOCK: usize = SAMPLES_PER_SECOND as usize / 25 * FRAME;
/// No block is ever larger.
pub const BLOCK_LIMIT: usize = 2 * BLOCK;
const POLL: Duration = Duration::from_millis(10);
/// In units of 100 nanoseconds. Longer than any delay of the thread.
const DEVICE_BUFFER: i64 = 2_000_000;
/// How often to look for another default device.
const DEVICE_CHECK: Duration = Duration::from_secs(2);
/// A server may have no output device, or get one later.
const RETRY: Duration = Duration::from_secs(5);

/// Turns the recording on and off. It starts turned off.
#[derive(Clone, Default)]
pub struct Switch(Arc<(Mutex<bool>, Condvar)>);

impl Switch {
    fn state(&self) -> MutexGuard<'_, bool> {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn turn(&self, on: bool) {
        *self.state() = on;
        self.0.1.notify_all();
    }

    fn is_on(&self) -> bool {
        *self.state()
    }

    fn wait_until_on(&self) {
        let waiting = self.0.1.wait_while(self.state(), |on| !*on);
        drop(waiting.unwrap_or_else(PoisonError::into_inner));
    }
}

/// Records on a new thread for as long as the process runs. Silence is left out.
pub fn start(switch: Switch, send: impl Fn(Vec<u8>) + Send + 'static) {
    thread::spawn(move || {
        // SAFETY: the thread is new and never ends COM, which lives as long as the process.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let mut last_error = None;
        loop {
            switch.wait_until_on();
            match record(&switch, &send) {
                Ok(()) => last_error = None,
                Err(error) => {
                    // Also when somebody unplugs the device.
                    if last_error.replace(error.code()) != Some(error.code()) {
                        log(&format!("no sound: {error}"));
                    }
                    thread::sleep(RETRY);
                }
            }
        }
    });
}

/// Returns when it is turned off or when another device became the default.
fn record(switch: &Switch, send: &impl Fn(Vec<u8>)) -> Result<()> {
    // SAFETY: COM is initialized on this thread, and the class implements the interface.
    let devices: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }?;
    let device = default_device(&devices)?;
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS,
        nSamplesPerSec: SAMPLES_PER_SECOND,
        nAvgBytesPerSec: SAMPLES_PER_SECOND * FRAME as u32,
        nBlockAlign: FRAME as u16,
        wBitsPerSample: BITS_PER_SAMPLE,
        cbSize: 0,
    };
    // SAFETY: the interfaces are live, and the format is a live local that describes itself. Windows
    // converts from the format of the device.
    let recorder = unsafe {
        let client = devices
            .GetDefaultAudioEndpoint(eRender, eConsole)?
            .Activate::<IAudioClient>(CLSCTX_ALL, None)?;
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            DEVICE_BUFFER,
            0,
            &format,
            None,
        )?;
        let recorder: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        recorder
    };
    let mut block = Vec::with_capacity(BLOCK_LIMIT);
    let mut checked = Instant::now();
    while switch.is_on() {
        let has_new = read(&recorder, &mut block)?;
        // The rest follows when nothing plays any more.
        while block.len() >= BLOCK || (!has_new && !block.is_empty()) {
            let rest = block.split_off(block.len().min(BLOCK));
            let full = std::mem::replace(&mut block, rest);
            if !is_silent(&full) {
                send(full);
            }
        }
        if checked.elapsed() > DEVICE_CHECK {
            checked = Instant::now();
            if default_device(&devices)? != device {
                return Ok(());
            }
        }
        thread::sleep(POLL);
    }
    Ok(())
}

/// Appends everything that was played since the last call. Returns whether there was anything.
fn read(recorder: &IAudioCaptureClient, block: &mut Vec<u8>) -> Result<bool> {
    let mut has_new = false;
    // SAFETY: the interface is live. Windows gives a buffer with the reported number of frames, which
    // stays valid until it is released, after the copy. A silent one has no valid content.
    unsafe {
        while recorder.GetNextPacketSize()? > 0 {
            let mut start = std::ptr::null_mut();
            let (mut frames, mut flags) = (0, 0);
            recorder.GetBuffer(&mut start, &mut frames, &mut flags, None, None)?;
            let length = frames as usize * FRAME;
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || start.is_null() {
                block.resize(block.len() + length, 0);
            } else {
                block.extend_from_slice(std::slice::from_raw_parts(start, length));
            }
            recorder.ReleaseBuffer(frames)?;
            has_new = true;
        }
    }
    Ok(has_new)
}

/// The identifier of the device that plays the sound of most programs.
fn default_device(devices: &IMMDeviceEnumerator) -> Result<Vec<u16>> {
    // SAFETY: the interface is live. The string is copied before it is freed, as documented.
    unsafe {
        let name = devices
            .GetDefaultAudioEndpoint(eRender, eConsole)?
            .GetId()?;
        let copy = name.as_wide().to_vec();
        CoTaskMemFree(Some(name.0.cast()));
        Ok(copy)
    }
}

fn is_silent(block: &[u8]) -> bool {
    block.iter().all(|byte| *byte == 0)
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::mpsc::channel;

    use super::*;

    #[test]
    #[ignore = "needs an output device and the Windows Audio service, and plays a sound"]
    fn records_what_another_program_plays() {
        let (sender, blocks) = channel();
        let switch = Switch::default();
        start(switch.clone(), move |block| {
            let _ = sender.send(block);
        });
        switch.turn(true);
        thread::sleep(Duration::from_secs(1));
        let play = "$s = [IO.MemoryStream]::new(); $w = [IO.BinaryWriter]::new($s)
            $w.Write([Text.Encoding]::ASCII.GetBytes('RIFF')); $w.Write(88236)
            $w.Write([Text.Encoding]::ASCII.GetBytes('WAVEfmt ')); $w.Write(16)
            $w.Write([int16]1); $w.Write([int16]1); $w.Write(44100); $w.Write(88200)
            $w.Write([int16]2); $w.Write([int16]16)
            $w.Write([Text.Encoding]::ASCII.GetBytes('data')); $w.Write(88200)
            for ($i = 0; $i -lt 44100; $i++) { $w.Write([int16](8000 * [Math]::Sin($i / 16))) }
            $s.Position = 0; [Media.SoundPlayer]::new($s).PlaySync()";
        let status = Command::new("powershell")
            .args(["-NoProfile", "-Command", play])
            .status()
            .unwrap();
        assert!(status.success());
        thread::sleep(Duration::from_millis(500));
        let heard: usize = blocks.try_iter().map(|block| block.len()).sum();
        println!("{heard} bytes");
        // One second, at least most of it.
        assert!(heard > SAMPLES_PER_SECOND as usize * FRAME / 2);
        assert!(blocks.try_iter().all(|block| block.len() <= BLOCK_LIMIT));
    }
}
