//! Windows HDR desktops use linear scRGB. Map their highlights into the
//! existing 8-bit SDR wire format without clipping all values above white.
use half::f16;
use std::sync::LazyLock;

static SDR: LazyLock<Vec<u8>> = LazyLock::new(|| {
    (0..=u16::MAX)
        .map(|bits| {
            let v = f16::from_bits(bits).to_f32();
            if v.is_nan() || v <= 0.0 {
                return 0;
            }
            // 1.0 scRGB is 80 nits. Keep shadows linear; use a smooth shoulder
            // above 60 nits. Match the slope at the join to avoid banding.
            let mapped = if v <= 0.75 {
                v
            } else {
                1.0 - 0.25 / (1.0 + 4.0 * (v - 0.75))
            };
            let srgb = if mapped <= 0.0031308 {
                mapped * 12.92
            } else {
                1.055 * mapped.powf(1.0 / 2.4) - 0.055
            };
            (srgb * 255.0).round() as u8
        })
        .collect()
});

pub(super) fn row(src: &[u8], dst: &mut [u8]) {
    debug_assert_eq!(src.len(), dst.len() * 2);
    let lut = &*SDR;
    for (pixel, bgra) in src.chunks_exact(8).zip(dst.chunks_exact_mut(4)) {
        let channel = |i: usize| lut[u16::from_le_bytes([pixel[i], pixel[i + 1]]) as usize];
        bgra.copy_from_slice(&[channel(4), channel(2), channel(0), 255]);
    }
}

#[test]
fn scrgb_is_monotonic_preserves_highlights_and_swaps_red_blue() {
    let lut = &*SDR;
    assert!(lut[..=0x7c00].windows(2).all(|v| v[0] <= v[1]));
    assert!(lut[0x3c00] < lut[0x4000] && lut[0x4000] < lut[0x4400]);
    let mut output = [0; 8];
    row(
        &[
            0, 0x3c, 0, 0x38, 0, 0, 0, 0, 0, 0x7e, 0, 0xbc, 0, 0x7c, 0, 0,
        ],
        &mut output,
    );
    assert_eq!(output, [0, 188, lut[0x3c00], 255, 255, 0, 0, 255]);
}
