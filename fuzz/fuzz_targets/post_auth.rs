//! The connection sequence and session that follow the security layer.
#![no_main]

use winrdpd_fuzz::{Stage, ignore_caught_panics, serve};

libfuzzer_sys::fuzz_target!(init: ignore_caught_panics(), |input: &[u8]| {
    serve(Stage::PostAuth, input)
});
