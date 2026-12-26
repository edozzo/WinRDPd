//! Synthetic desktop: color bars and a frame counter drawn as a row of bits.

use std::num::{NonZeroU16, NonZeroUsize};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ironrdp_server::{
    BitmapUpdate, DesktopSize, DisplayContext, DisplayUpdate, PixelFormat, RdpServerDisplay,
    RdpServerDisplayUpdates, ServerResult,
};
use tokio::time::{Interval, MissedTickBehavior, interval};

pub const WIDTH: NonZeroU16 = NonZeroU16::new(800).unwrap();
pub const HEIGHT: NonZeroU16 = NonZeroU16::new(600).unwrap();

const FRAME_INTERVAL: Duration = Duration::from_millis(100);
const BYTES_PER_PIXEL: usize = 4;
const STRIDE: NonZeroUsize = NonZeroUsize::new(WIDTH.get() as usize * BYTES_PER_PIXEL).unwrap();

/// Blue, green, red and padding, as `PixelFormat::BgrX32` stores them.
const BARS: [[u8; BYTES_PER_PIXEL]; 4] = [[255, 0, 0, 0], [0, 255, 0, 0], [0, 0, 255, 0], [128; 4]];

pub const COUNTER_BITS: usize = 32;
pub const COUNTER_TOP: usize = HEIGHT.get() as usize - 32;
pub const BIT_WIDTH: usize = WIDTH.get() as usize / COUNTER_BITS;

pub struct SyntheticDisplay {
    /// Counts the display streams opened, so tests can prove that a refused client
    /// never reached the desktop.
    pub streams_opened: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl RdpServerDisplay for SyntheticDisplay {
    async fn size(&mut self) -> DesktopSize {
        DesktopSize {
            width: WIDTH.get(),
            height: HEIGHT.get(),
        }
    }

    async fn updates(
        &mut self,
        _context: DisplayContext,
    ) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        self.streams_opened.fetch_add(1, Ordering::Relaxed);
        let mut ticks = interval(FRAME_INTERVAL);
        // A slow client must get fewer frames, not a burst of late ones.
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Ok(Box::new(SyntheticUpdates { ticks, counter: 0 }))
    }

    async fn offers_display_control(&mut self) -> bool {
        false
    }
}

/// Frames are drawn on demand, so none accumulate while the client is slow.
struct SyntheticUpdates {
    ticks: Interval,
    counter: u32,
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for SyntheticUpdates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        // The only await point is cancel safe, and the counter changes after it.
        self.ticks.tick().await;
        self.counter = self.counter.wrapping_add(1);
        Ok(Some(DisplayUpdate::Bitmap(BitmapUpdate {
            x: 0,
            y: 0,
            width: WIDTH,
            height: HEIGHT,
            format: PixelFormat::BgrX32,
            data: draw_frame(self.counter).into(),
            stride: STRIDE,
        })))
    }
}

fn draw_frame(counter: u32) -> Vec<u8> {
    let width = usize::from(WIDTH.get());
    let mut frame = Vec::with_capacity(STRIDE.get() * usize::from(HEIGHT.get()));
    for y in 0..usize::from(HEIGHT.get()) {
        for x in 0..width {
            let pixel = if y >= COUNTER_TOP {
                // The most significant bit is leftmost.
                let bit = counter >> (COUNTER_BITS - 1 - x / BIT_WIDTH) & 1;
                [if bit == 1 { u8::MAX } else { 0 }; BYTES_PER_PIXEL]
            } else {
                BARS[x * BARS.len() / width]
            };
            frame.extend_from_slice(&pixel);
        }
    }
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_has_the_declared_size_and_encodes_the_counter() {
        let frame = draw_frame(0x8000_0001);
        assert_eq!(frame.len(), 800 * 600 * 4);

        let bit = |index: usize| {
            let x = index * BIT_WIDTH + BIT_WIDTH / 2;
            frame[COUNTER_TOP * STRIDE.get() + x * BYTES_PER_PIXEL]
        };
        assert_eq!((bit(0), bit(1), bit(30), bit(31)), (255, 0, 0, 255));
    }
}
