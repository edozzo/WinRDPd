//! Timeline of capture availability against session events.

use std::thread::sleep;
use std::time::{Duration, Instant};

use windows::core::{HRESULT, Result};

use crate::capture::{Capture, Duplicator};
use crate::session::{SessionEvent, SessionEvents};

const RETRY_INTERVAL: Duration = Duration::from_millis(100);

pub fn run(duration: Duration) -> Result<()> {
    let events = SessionEvents::register()?;
    let started = Instant::now();
    let mut duplicator = None;
    let mut last_failure: Option<HRESULT> = None;
    let mut locked_at: Option<Instant> = None;
    let (mut images, mut images_while_locked) = (0_u32, 0_u32);

    println!("watching for {} s", duration.as_secs());
    while started.elapsed() < duration {
        for event in events.poll() {
            println!("{:8.3} {event:?}", started.elapsed().as_secs_f64());
            match event {
                SessionEvent::Locked => locked_at = Some(Instant::now()),
                SessionEvent::Unlocked => locked_at = None,
                SessionEvent::DisplayChanged => {}
            }
        }

        let result = match &duplicator {
            None => Duplicator::primary().map(|new| {
                println!("{:8.3} capture started", started.elapsed().as_secs_f64());
                last_failure = None;
                duplicator = Some(new);
            }),
            Some(active) => active.capture().map(|capture| {
                if let Capture::Image(summary) = capture {
                    images += 1;
                    if let Some(locked_at) = locked_at {
                        images_while_locked += 1;
                        println!(
                            "{:8.3} image {:.3} s after lock: {summary:?}",
                            started.elapsed().as_secs_f64(),
                            locked_at.elapsed().as_secs_f64()
                        );
                    }
                }
            }),
        };
        if let Err(error) = result {
            duplicator = None;
            // Retries fail the same way for as long as the session is locked.
            if last_failure != Some(error.code()) {
                println!(
                    "{:8.3} no capture: {error}",
                    started.elapsed().as_secs_f64()
                );
                last_failure = Some(error.code());
            }
            sleep(RETRY_INTERVAL);
        }
    }
    println!("images={images} images_while_locked={images_while_locked}");
    Ok(())
}
