//! Image analysis: perceptual luminance, value quantization and shape
//! simplification.

pub mod simplify;
pub mod value;

#[allow(unused_imports)]
pub use simplify::{simplify_regions, CacheKey};
