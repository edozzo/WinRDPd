//! What the clipboards of the client and of the desktop tell each other.

use crate::capture::BYTES_PER_PIXEL;

/// Enough for an uncompressed image of 3840 × 2160 pixels.
pub const CONTENT_LIMIT: usize = 3840 * 2160 * BYTES_PER_PIXEL + 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Format {
    /// UTF-16 that ends with NUL.
    Text,
    /// A device independent bitmap without a file header.
    Image,
    Html,
    RichText,
}

impl Format {
    pub const ALL: [Self; 4] = [Self::Text, Self::Image, Self::Html, Self::RichText];

    /// The number of a standard format, or the name that Windows gives a number at run time.
    pub fn identity(self) -> Identity {
        match self {
            Self::Text => Identity::Number(13),
            Self::Image => Identity::Number(8),
            Self::Html => Identity::Name("HTML Format"),
            Self::RichText => Identity::Name("Rich Text Format"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Identity {
    Number(u32),
    Name(&'static str),
}

/// Both sides send the same messages. The content follows only when somebody pastes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Share {
    /// The clipboard of the sender now holds these formats, each at most once and in order.
    Offer(Vec<Format>),
    /// Asks for what the receiver offered.
    Request { id: u32, format: Format },
    /// Answers the request with the same number. `None` means that there is nothing to paste.
    Content { id: u32, bytes: Option<Vec<u8>> },
}

/// Returns the content without anything behind its end, or `None` if programs could misread it.
pub fn checked(format: Format, mut bytes: Vec<u8>) -> Option<Vec<u8>> {
    let end = match format {
        Format::Text => {
            let (units, _) = bytes.as_chunks::<2>();
            2 * units.iter().take_while(|unit| **unit != [0, 0]).count()
        }
        Format::Html | Format::RichText => bytes.iter().take_while(|byte| **byte != 0).count(),
        Format::Image => {
            let length = image_length(&bytes)?;
            bytes.truncate(length);
            return (bytes.len() == length).then_some(bytes);
        }
    };
    bytes.truncate(end);
    bytes.extend_from_slice(if format == Format::Text {
        &[0, 0]
    } else {
        &[0]
    });
    (bytes.len() <= CONTENT_LIMIT).then_some(bytes)
}

/// The size of a bitmap according to its header. Compressed ones have no size that could be
/// checked, so they are refused.
fn image_length(bytes: &[u8]) -> Option<usize> {
    const UNCOMPRESSED: u32 = 0;
    const BIT_FIELDS: u32 = 3;
    let u32_at = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    let header = u32_at(0)?;
    if ![40, 52, 56, 108, 124].contains(&header) {
        return None;
    }
    let width = u64::from(u32_at(4)?);
    // A negative height means that the first row is the top one.
    let height = u64::from((u32_at(8)? as i32).unsigned_abs());
    let bits = u16::from_le_bytes(bytes.get(14..16)?.try_into().ok()?);
    let (compression, used_colors) = (u32_at(16)?, u64::from(u32_at(32)?));
    let is_direct = match bits {
        1 | 4 | 8 => false,
        16 | 24 | 32 => true,
        _ => return None,
    };
    let masks = match compression {
        UNCOMPRESSED => 0,
        // Longer headers contain the masks.
        BIT_FIELDS if bits == 16 || bits == 32 => 12 * u64::from(header == 40),
        _ => return None,
    };
    let colors = match used_colors {
        0 if !is_direct => 1 << bits,
        0..=256 => used_colors,
        _ => return None,
    };
    if width == 0 || height == 0 || width > i32::MAX as u64 {
        return None;
    }
    // Rows are padded to four bytes.
    let row = (width * u64::from(bits)).div_ceil(32) * 4;
    let length = (u64::from(header) + masks + colors * 4).checked_add(row.checked_mul(height)?)?;
    usize::try_from(length)
        .ok()
        .filter(|length| *length <= CONTENT_LIMIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: i32, height: i32, bits: u16, body: usize) -> Vec<u8> {
        let mut bytes = 40_u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&width.to_le_bytes());
        bytes.extend_from_slice(&height.to_le_bytes());
        bytes.extend_from_slice(&[1, 0]);
        bytes.extend_from_slice(&bits.to_le_bytes());
        bytes.resize(40 + body, 0);
        bytes
    }

    #[test]
    fn text_ends_at_its_first_nul() {
        let text = |bytes: &[u8]| checked(Format::Text, bytes.to_vec()).unwrap();
        assert_eq!(text(&[65, 0, 0, 0, 66, 0]), [65, 0, 0, 0]);
        // Neither an end nor a whole last character.
        assert_eq!(text(&[65, 0, 66]), [65, 0, 0, 0]);
        // The zero bytes of two characters are not an end.
        assert_eq!(text(&[65, 0, 0, 1]), [65, 0, 0, 1, 0, 0]);
        assert_eq!(checked(Format::Html, b"a\0b".to_vec()).unwrap(), b"a\0");
        assert_eq!(checked(Format::RichText, Vec::new()).unwrap(), b"\0");
    }

    #[test]
    fn image_must_hold_all_its_pixels() {
        let length = |bytes| checked(Format::Image, bytes).map(|bytes| bytes.len());
        // Three pixels of 24 bits take twelve bytes for each row.
        assert_eq!(length(image(3, 2, 24, 24)), Some(64));
        assert_eq!(length(image(3, -2, 24, 30)), Some(64));
        assert_eq!(length(image(3, 2, 24, 23)), None);
        // The palette has 256 colors.
        assert_eq!(length(image(4, 1, 8, 1028)), Some(1068));
        assert_eq!(length(image(4, 1, 8, 1027)), None);
        for hostile in [
            image(0, 1, 32, 64),
            image(-1, 1, 32, 64),
            image(1, 0, 32, 64),
            image(1, 1, 7, 64),
            image(i32::MAX, i32::MIN, 32, 64),
            vec![40, 0, 0, 0],
            Vec::new(),
        ] {
            assert_eq!(length(hostile), None);
        }
    }
}
