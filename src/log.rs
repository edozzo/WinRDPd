//! Messages for the operator. They must never contain credentials or keystrokes.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::SystemTime;

/// The previous file is kept once, so the log never uses more than twice this size.
const FILE_LIMIT: u64 = 1024 * 1024;

type Sink = Box<dyn Fn(&str) + Send + Sync>;
static SINK: OnceLock<Sink> = OnceLock::new();

/// Chooses where messages go. Without this call they go to the standard output.
pub fn set_sink(sink: impl Fn(&str) + Send + Sync + 'static) {
    // A second call would be a mistake, and the first choice stays valid.
    let _ = SINK.set(Box::new(sink));
}

pub fn log(message: &str) {
    match SINK.get() {
        Some(sink) => sink(message),
        None => println!("{message}"),
    }
}

/// A sink that appends to a file. Failures are ignored, because nothing else can report them.
pub fn file_sink(path: PathBuf) -> impl Fn(&str) + Send + Sync + 'static {
    move |message| {
        if fs::metadata(&path).is_ok_and(|file| file.len() > FILE_LIMIT) {
            let _ = fs::rename(&path, path.with_extension("old.txt"));
        }
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        // One write call per line, because two processes share the file.
        let line = format!("{:.3} {}\n", now.as_secs_f64(), printable(message));
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

/// Keeps text from the network from forging lines.
fn printable(message: &str) -> String {
    message
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_cannot_forge_a_line() {
        assert_eq!(printable("a\r\nb\u{1b}[0m"), "a  b [0m");
    }
}
