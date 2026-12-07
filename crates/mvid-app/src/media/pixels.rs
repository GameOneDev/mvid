//! The pixel types of [`super::RgbaFrame`]. With the `gui` feature these
//! are egui's own ([`Color32`], [`ColorImage`]), so the window hands a
//! frame's pixels to its texture without a copy. Without it (an embedding
//! host renders frames itself) they are minimal stand-ins with the same
//! layout and the few methods the frame store uses.

#[cfg(feature = "gui")]
pub use egui::{Color32, ColorImage};

#[cfg(not(feature = "gui"))]
pub use standin::{Color32, ColorImage};

#[cfg(not(feature = "gui"))]
mod standin {
    /// One pixel as `R,G,B,A` bytes (premultiplied alpha), laid out like
    /// egui's `Color32`.
    #[repr(transparent)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct Color32(pub [u8; 4]);

    // SAFETY: a plain `[u8; 4]` (repr(transparent)): no padding, every bit
    // pattern valid, all zeroes valid.
    unsafe impl bytemuck::Zeroable for Color32 {}
    // SAFETY: as above.
    unsafe impl bytemuck::Pod for Color32 {}

    impl Color32 {
        pub const TRANSPARENT: Color32 = Color32([0, 0, 0, 0]);

        pub const fn r(self) -> u8 {
            self.0[0]
        }

        pub const fn g(self) -> u8 {
            self.0[1]
        }

        pub const fn b(self) -> u8 {
            self.0[2]
        }

        pub const fn a(self) -> u8 {
            self.0[3]
        }

        pub const fn to_array(self) -> [u8; 4] {
            self.0
        }
    }

    /// A tightly packed RGBA image (`size` = `[width, height]`), laid out
    /// like egui's `ColorImage`.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct ColorImage {
        pub size: [usize; 2],
        pub pixels: Vec<Color32>,
    }

    impl ColorImage {
        /// `pixels` must hold `size[0] * size[1]` pixels.
        pub fn new(size: [usize; 2], pixels: Vec<Color32>) -> Self {
            assert_eq!(size[0] * size[1], pixels.len(), "image size and pixels");
            Self { size, pixels }
        }
    }
}
