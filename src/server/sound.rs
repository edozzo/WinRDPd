//! The sound channel of the client.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
use ironrdp_rdpsnd::server::{NegotiatedFormat, RdpsndError};
use ironrdp_server::{
    RdpsndServerHandler, RdpsndServerMessage, ServerEvent, ServerEventSender, SoundServerFactory,
};
use tokio::sync::Semaphore;
use tokio::sync::mpsc::UnboundedSender;

use crate::sound::{BITS_PER_SAMPLE, CHANNELS, FRAME, SAMPLES_PER_SECOND};

/// How many blocks may wait for a slow connection. Later ones are dropped, so that the sound does
/// not fall behind the picture.
const WAITING_LIMIT: usize = 8;

type Switch = Box<dyn Fn(bool) + Send + Sync>;

/// Passes the sound of the desktop to the client. Clones share the connection.
#[derive(Clone)]
pub struct Sound(Arc<Shared>);

struct Shared {
    /// Tells the desktop whether anybody listens.
    switch: Switch,
    waiting: Arc<Semaphore>,
    start: Instant,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    events: Option<UnboundedSender<ServerEvent>>,
    /// Set while the current client listens. A new client has a new one.
    listening: Arc<AtomicBool>,
}

impl Sound {
    pub fn new(switch: impl Fn(bool) + Send + Sync + 'static) -> Self {
        Self(Arc::new(Shared {
            switch: Box::new(switch),
            waiting: Arc::new(Semaphore::new(WAITING_LIMIT)),
            start: Instant::now(),
            state: Mutex::default(),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A new desktop must learn whether to send sound.
    pub fn desktop_started(&self) {
        let is_listening = self.state().listening.load(Ordering::Relaxed);
        if is_listening {
            (self.0.switch)(true);
        }
    }

    #[cfg(test)]
    pub fn listen_for_test(&self) {
        self.state().listening.store(true, Ordering::Relaxed);
    }

    /// Sends a block of samples to the client, unless too many wait already.
    pub fn receive(&self, samples: Vec<u8>) {
        let state = self.state();
        let listening = Arc::clone(&state.listening);
        if !listening.load(Ordering::Relaxed) {
            return;
        }
        let Some(events) = &state.events else { return };
        let Ok(permit) = Arc::clone(&self.0.waiting).try_acquire_owned() else {
            return;
        };
        // Clients expect that it wraps around.
        let time = self.0.start.elapsed().as_millis() as u32;
        // Fails only when the server is ending.
        let _ = events.send(ServerEvent::RdpsndWithValidity {
            message: RdpsndServerMessage::Wave(samples, time),
            permit: Some(permit),
            is_current: Box::new(move || listening.load(Ordering::Relaxed)),
        });
    }
}

impl ServerEventSender for Sound {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        self.state().events = Some(sender);
    }
}

impl SoundServerFactory for Sound {
    /// Runs for every connection.
    fn build_backend(&self) -> Box<dyn RdpsndServerHandler> {
        let listening = Arc::new(AtomicBool::new(false));
        self.state().listening = Arc::clone(&listening);
        Box::new(Backend {
            sound: self.clone(),
            listening,
            formats: [AudioFormat {
                format: WaveFormat::PCM,
                n_channels: CHANNELS,
                n_samples_per_sec: SAMPLES_PER_SECOND,
                n_avg_bytes_per_sec: SAMPLES_PER_SECOND * FRAME as u32,
                n_block_align: FRAME as u16,
                bits_per_sample: BITS_PER_SAMPLE,
                data: None,
            }],
        })
    }
}

struct Backend {
    sound: Sound,
    listening: Arc<AtomicBool>,
    formats: [AudioFormat; 1],
}

impl std::fmt::Debug for Backend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Backend")
    }
}

impl RdpsndServerHandler for Backend {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_format<'a>(
        &mut self,
        common: &'a [NegotiatedFormat],
    ) -> Option<&'a NegotiatedFormat> {
        common.first()
    }

    fn start(&mut self, _format: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        self.listening.store(true, Ordering::Relaxed);
        (self.sound.0.switch)(true);
        Ok(())
    }

    fn stop(&mut self) {
        if self.listening.swap(false, Ordering::Relaxed) {
            (self.sound.0.switch)(false);
        }
    }
}

impl Drop for Backend {
    /// The client may leave without closing the channel.
    fn drop(&mut self) {
        self.stop();
    }
}
