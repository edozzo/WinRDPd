//! The shape of the mouse pointer, which clients draw themselves.

/// The largest side that RDP allows.
const MAX_SIDE: u16 = 384;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pointer {
    Hidden,
    Shape(Shape),
}

/// A pointer in the layout of RDP, with the bottom row first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shape {
    pub width: u16,
    pub height: u16,
    /// The pixel that points, counted from the top left.
    pub hot: (u16, u16),
    pub pixels: Pixels,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pixels {
    /// Blue, green, red and opacity.
    Alpha(Vec<u8>),
    /// The mask has one bit per pixel and keeps the screen where it is set. Then the color, three
    /// bytes per pixel, inverts the screen. Rows are padded to two bytes.
    Masked { mask: Vec<u8>, color: Vec<u8> },
}

impl Shape {
    /// Checks that all the lengths agree.
    pub fn new(width: u16, height: u16, hot: (u16, u16), pixels: Pixels) -> Option<Self> {
        let sides = 1..=MAX_SIDE;
        if !sides.contains(&width) || !sides.contains(&height) || hot.0 >= width || hot.1 >= height
        {
            return None;
        }
        let rows = usize::from(height);
        let fits = match &pixels {
            Pixels::Alpha(pixels) => pixels.len() == usize::from(width) * 4 * rows,
            Pixels::Masked { mask, color } => {
                mask.len() == mask_row(width) * rows && color.len() == color_row(width) * rows
            }
        };
        fits.then_some(Self {
            width,
            height,
            hot,
            pixels,
        })
    }

    /// Converts a pointer with 32 bits per pixel and the top row first.
    pub fn from_alpha(source: &Source<'_>) -> Option<Self> {
        let row = usize::from(source.width) * 4;
        let mut pixels = Vec::new();
        for y in (0..source.height).rev() {
            pixels.extend_from_slice(source.row(y)?.get(..row)?);
        }
        Self::new(
            source.width,
            source.height,
            source.hot,
            Pixels::Alpha(pixels),
        )
    }

    /// Converts a pointer whose fourth byte tells whether the pixel inverts the screen.
    pub fn from_masked_color(source: &Source<'_>) -> Option<Self> {
        Self::masked(source, |x, y| {
            let start = usize::from(x) * 4;
            let [blue, green, red, inverts] =
                source.row(y)?.get(start..start + 4)?.try_into().ok()?;
            Some((inverts != 0, [blue, green, red]))
        })
    }

    /// Converts a pointer of two images with one bit per pixel, the mask above the colors.
    pub fn from_monochrome(source: &Source<'_>) -> Option<Self> {
        let source = &Source {
            height: source.height / 2,
            ..*source
        };
        let bit = |x: u16, y: u16| {
            let byte = source.row(y)?.get(usize::from(x / 8))?;
            Some(byte & (0x80 >> (x % 8)) != 0)
        };
        Self::masked(source, |x, y| {
            let color = if bit(x, source.height + y)? { 255 } else { 0 };
            Some((bit(x, y)?, [color; 3]))
        })
    }

    fn masked(
        source: &Source<'_>,
        pixel: impl Fn(u16, u16) -> Option<(bool, [u8; 3])>,
    ) -> Option<Self> {
        let (width, height) = (source.width, source.height);
        if width > MAX_SIDE || height > MAX_SIDE {
            return None;
        }
        let mut mask = Vec::new();
        let mut color = Vec::new();
        for y in (0..height).rev() {
            let mut mask_bits = vec![0; mask_row(width)];
            let mut colors = vec![0; color_row(width)];
            for x in 0..width {
                let (keeps, bytes) = pixel(x, y)?;
                let x = usize::from(x);
                if keeps {
                    mask_bits[x / 8] |= 0x80 >> (x % 8);
                }
                colors[x * 3..x * 3 + 3].copy_from_slice(&bytes);
            }
            mask.extend(mask_bits);
            color.extend(colors);
        }
        Self::new(width, height, source.hot, Pixels::Masked { mask, color })
    }
}

/// A pointer as Windows describes it.
#[derive(Clone, Copy)]
pub struct Source<'a> {
    pub width: u16,
    pub height: u16,
    pub hot: (u16, u16),
    /// Bytes from one row to the next.
    pub pitch: usize,
    pub bytes: &'a [u8],
}

impl Source<'_> {
    fn row(&self, y: u16) -> Option<&[u8]> {
        let start = usize::from(y).checked_mul(self.pitch)?;
        self.bytes.get(start..start.checked_add(self.pitch)?)
    }
}

fn mask_row(width: u16) -> usize {
    usize::from(width).div_ceil(16) * 2
}

fn color_row(width: u16) -> usize {
    (usize::from(width) * 3).next_multiple_of(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(width: u16, height: u16, pitch: usize, bytes: &[u8]) -> Source<'_> {
        Source {
            width,
            height,
            hot: (0, 0),
            pitch,
            bytes,
        }
    }

    #[test]
    fn alpha_rows_are_turned_over_without_padding() {
        let bytes = [1, 2, 3, 4, 0, 0, 0, 0, 5, 6, 7, 8, 0, 0, 0, 0];
        let shape = Shape::from_alpha(&source(1, 2, 8, &bytes)).unwrap();
        assert_eq!(shape.pixels, Pixels::Alpha(vec![5, 6, 7, 8, 1, 2, 3, 4]));
    }

    #[test]
    fn monochrome_pointers_can_invert_the_screen() {
        // Black, white, transparent and inverting, in one row.
        let shape = Shape::from_monochrome(&source(4, 2, 1, &[0b0011_0000, 0b0101_0000])).unwrap();
        let Pixels::Masked { mask, color } = shape.pixels else {
            panic!("other kind")
        };
        assert_eq!((shape.height, mask), (1, vec![0b0011_0000, 0]));
        assert_eq!(color, [0, 0, 0, 255, 255, 255, 0, 0, 0, 255, 255, 255]);
    }

    #[test]
    fn masked_color_pads_each_row() {
        let shape =
            Shape::from_masked_color(&source(1, 2, 4, &[1, 2, 3, 0, 4, 5, 6, 255])).unwrap();
        assert_eq!(
            shape.pixels,
            Pixels::Masked {
                mask: vec![0x80, 0, 0, 0],
                color: vec![4, 5, 6, 0, 1, 2, 3, 0],
            }
        );
    }

    #[test]
    fn inconsistent_pointers_are_refused() {
        assert!(Shape::from_alpha(&source(2, 2, 8, &[0; 15])).is_none());
        assert!(Shape::from_alpha(&source(2, 1, 4, &[0; 4])).is_none());
        assert!(Shape::from_monochrome(&source(8, 1, 1, &[0])).is_none());
        assert!(Shape::from_masked_color(&source(385, 1, 1540, &[0; 1540])).is_none());
        assert!(Shape::new(1, 1, (1, 0), Pixels::Alpha(vec![0; 4])).is_none());
        assert!(Shape::new(1, 1, (0, 0), Pixels::Alpha(vec![0; 3])).is_none());
    }
}
