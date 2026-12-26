//! Everything a client can send before it has authenticated: X.224 negotiation and CredSSP.
#![no_main]

use winrdpd_fuzz::{Stage, ignore_caught_panics, serve};

libfuzzer_sys::fuzz_target!(init: ignore_caught_panics(), |input: &[u8]| {
    serve(Stage::PreAuth, input)
});
