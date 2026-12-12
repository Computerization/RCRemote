use super::*;

const BLACK: [u8; 4] = [0, 0, 0, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];
const RED: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [255, 0, 0, 255];
const CYAN: [u8; 4] = [255, 255, 0, 255];
const MAGENTA: [u8; 4] = [255, 0, 255, 255];
const YELLOW: [u8; 4] = [0, 255, 255, 255];
const COLORS: [[u8; 4]; 8] = [RED, GREEN, BLUE, WHITE, BLACK, CYAN, MAGENTA, YELLOW];

#[test]
fn reference_plane_layouts() {
    // Fixed bytes from MS-RDPEGFX §§3.3.8.3.1–3.3.8.3.3.
    // Top row R,G,B,W; bottom row K,C,M,Y. Each row supplies both
    // AVC444v2 column classes, and the V1 layout separates rows in aux.y.
    let bgra = COLORS.concat();
    for variant in [Variant::V1, Variant::V2] {
        let pair = pack_bgra(variant, 4, 2, 16, &bgra).unwrap();
        assert_eq!(&pair.main.y[..8], &[53, 182, 17, 254, 0, 200, 71, 236]);
        assert_eq!(&pair.main.u[..2], &[103, 152]);
        assert_eq!(&pair.main.v[..2], &[98, 156]);
        match variant {
            Variant::V1 => {
                assert_eq!((pair.aux.width, pair.aux.height), (4, 16));
                assert_eq!(&pair.aux.y[0..4], &[128, 156, 226, 0]); // B4
                assert_eq!(&pair.aux.y[32..36], &[128, 0, 243, 139]); // B5
                assert_eq!(&pair.aux.u[..2], &[29, 128]); // B6
                assert_eq!(&pair.aux.v[..2], &[12, 128]); // B7
            }
            Variant::V2 => {
                assert_eq!((pair.aux.width, pair.aux.height), (4, 2));
                assert_eq!(pair.aux.y, [29, 128, 12, 128, 156, 0, 0, 139]); // B4/B5
                assert_eq!(pair.aux.u, [128, 128]); // B6/B7
                assert_eq!(pair.aux.v, [226, 243]); // B8/B9
            }
        }
    }
}

#[test]
fn v1_aux_rows_wrap_after_a_macroblock() {
    let mut bgra = BLACK.repeat(2 * 18);
    bgra[15 * 8..15 * 8 + 8].copy_from_slice(&[RED, BLUE].concat());
    bgra[17 * 8..17 * 8 + 8].copy_from_slice(&[GREEN, YELLOW].concat());
    let pair = pack_bgra(Variant::V1, 2, 18, 8, &bgra).unwrap();
    assert_eq!(pair.aux.height, 32);
    assert_eq!(&pair.aux.y[14..16], &[99, 255]); // source row 15 U
    assert_eq!(&pair.aux.y[30..32], &[255, 116]); // source row 15 V
    assert_eq!(&pair.aux.y[32..34], &[29, 0]); // source row 17 U
    assert_eq!(&pair.aux.y[48..50], &[12, 139]); // source row 17 V
}

#[test]
fn v2_reconstructs_independent_chroma_with_constant_luma() {
    // U and V differ on all four pixels of each block. The top-left
    // samples are recovered as (4*avg - the other three samples).
    let main = Yuv420 {
        width: 4,
        height: 2,
        y: vec![128; 8],
        u: vec![128, 128],
        v: vec![128, 128],
    };
    let aux = Yuv420 {
        width: 4,
        height: 2,
        y: vec![96, 160, 128, 128, 128, 128, 96, 160],
        u: vec![128, 160],
        v: vec![128, 96],
    };
    let bgra = reconstruct_bgra(Variant::V2, 4, 2, &main, &aux).unwrap();
    assert_eq!(
        bgra,
        [
            [187, 122, 128, 255],
            [68, 134, 128, 255],
            [68, 134, 128, 255],
            [187, 122, 128, 255],
            [128, 113, 178, 255],
            [128, 143, 77, 255],
            [128, 143, 77, 255],
            [128, 113, 178, 255],
        ]
        .concat()
    );
}

#[test]
fn coloured_one_pixel_patterns_survive_both_variants() {
    for variant in [Variant::V1, Variant::V2] {
        for (width, height) in [(1, 1), (2, 1), (1, 2), (3, 3), (5, 3), (6, 17), (19, 9)] {
            let stride = width * 4 + 7;
            let mut bgra = vec![0xAD; (height - 1) * stride + width * 4];
            for y in 0..height {
                for x in 0..width {
                    let mut pixel = COLORS[(x + 3 * y) % COLORS.len()];
                    pixel[3] = 37;
                    let i = y * stride + x * 4;
                    bgra[i..i + 4].copy_from_slice(&pixel);
                }
            }
            let pair = pack_bgra(variant, width, height, stride, &bgra).unwrap();
            let restored = reconstruct_bgra(variant, width, height, &pair.main, &pair.aux).unwrap();
            assert_eq!(restored.len(), width * height * 4);
            for y in 0..height {
                for x in 0..width {
                    let input = &bgra[y * stride + x * 4..][..4];
                    let output = &restored[(y * width + x) * 4..][..4];
                    for i in 0..3 {
                        assert!(
                            input[i].abs_diff(output[i]) <= 8,
                            "{variant:?}, {width}x{height} at ({x}, {y}): {input:?} -> {output:?}"
                        );
                    }
                    assert_eq!(output[3], 255);
                }
            }
        }
    }
}

#[test]
fn one_pixel_changes_refresh_dependent_samples_and_coded_padding() {
    let (width, height, stride) = (5, 17, 20);
    let regions = [
        Region {
            x: 2,
            y: 1,
            width: 1,
            height: 1,
        },
        Region {
            x: 4,
            y: 16,
            width: 1,
            height: 1,
        },
    ];
    for variant in [Variant::V1, Variant::V2] {
        let mut source = BLACK.repeat(width * height);
        let mut pair = pack_bgra(variant, width, height, stride, &source).unwrap();
        for (region, pixel) in regions.iter().zip([BLUE, RED]) {
            let i = region.y * stride + region.x * 4;
            source[i..i + 4].copy_from_slice(&pixel);
        }
        pack_bgra_regions(variant, width, height, stride, &source, &regions, &mut pair).unwrap();
        assert_eq!(
            pair,
            pack_bgra(variant, width, height, stride, &source).unwrap()
        );

        let decoded = reconstruct_bgra(variant, width, height, &pair.main, &pair.aux).unwrap();
        let dst_stride = stride + 13;
        let mut target = vec![0xAD; dst_stride * height];
        reconstruct_bgra_regions(
            variant,
            width,
            height,
            &pair.main,
            &pair.aux,
            &regions,
            dst_stride,
            &mut target,
        )
        .unwrap();
        let mut expected = vec![0xAD; target.len()];
        for region in regions {
            let dst = region.y * dst_stride + region.x * 4;
            let src = region.y * stride + region.x * 4;
            expected[dst..dst + 4].copy_from_slice(&decoded[src..src + 4]);
        }
        assert_eq!(target, expected);
    }
}

#[test]
fn validates_frame_planes_stride_and_regions_before_writing() {
    let variant = Variant::V2;
    assert_eq!(coded_dimensions(variant, 0, 1), Err(Error::Dimensions));
    assert_eq!(
        coded_dimensions(variant, usize::MAX, 1),
        Err(Error::Dimensions)
    );
    assert_eq!(
        coded_dimensions(variant, 8192, 8192),
        Err(Error::Dimensions)
    );
    assert_eq!(pack_bgra(variant, 2, 2, 7, &[0; 16]), Err(Error::Buffer));
    assert_eq!(pack_bgra(variant, 2, 2, 8, &[0; 15]), Err(Error::Buffer));
    assert_eq!(
        pack_bgra(variant, 2, 2, usize::MAX, &[0; 16]),
        Err(Error::Buffer)
    );

    let mut pair = pack_bgra(variant, 2, 2, 8, &BLACK.repeat(4)).unwrap();
    let original = pair.clone();
    let good = Region {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    };
    for bad in [
        Region { width: 0, ..good },
        Region { x: 2, ..good },
        Region {
            y: usize::MAX,
            ..good
        },
        Region {
            width: usize::MAX,
            ..good
        },
    ] {
        let regions = [good, bad];
        let mut output = [0xAD; 16];
        assert_eq!(
            reconstruct_bgra_regions(
                variant,
                2,
                2,
                &pair.main,
                &pair.aux,
                &regions,
                8,
                &mut output
            ),
            Err(Error::Region)
        );
        assert_eq!(output, [0xAD; 16]);
        assert_eq!(
            pack_bgra_regions(variant, 2, 2, 8, &RED.repeat(4), &regions, &mut pair),
            Err(Error::Region)
        );
        assert_eq!(pair, original);
    }

    pair.aux.u.pop();
    assert_eq!(
        reconstruct_bgra(variant, 2, 2, &pair.main, &pair.aux),
        Err(Error::Planes)
    );
    pair.aux = original.aux;
    pair.aux.width += 2;
    assert_eq!(
        reconstruct_bgra(variant, 2, 2, &pair.main, &pair.aux),
        Err(Error::Planes)
    );
}

#[test]
fn envelope_has_stable_wire_layout_and_bounded_borrowed_streams() {
    let main = [0, 0, 1, 0x65, 0x19];
    let aux = [0, 0, 1, 0x65, 0x2A, 0x82];
    let cap = ENVELOPE_HEADER_LEN + main.len() + aux.len();
    let data = encode_envelope(&main, &aux, cap).unwrap();
    assert_eq!(&data[..12], b"A44\x01\x05\0\0\0\x06\0\0\0");
    let parsed = decode_envelope(&data, cap).unwrap();
    assert_eq!(
        parsed,
        EncodedPair {
            main: &main,
            aux: &aux
        }
    );
    assert_eq!(parsed.main.as_ptr(), data[12..].as_ptr());
    assert_eq!(parsed.aux.as_ptr(), data[17..].as_ptr());
    assert_eq!(
        decode_envelope(&data, cap - 1),
        Err(Error::EnvelopeTooLarge)
    );
    assert_eq!(
        encode_envelope(&main, &aux, cap - 1),
        Err(Error::EnvelopeTooLarge)
    );
}

#[test]
fn envelope_rejects_invalid_version_lengths_and_trailing_bytes() {
    let cap = 100;
    let valid = encode_envelope(&[1], &[2], cap).unwrap();
    for n in 0..valid.len() {
        assert_eq!(decode_envelope(&valid[..n], cap), Err(Error::Envelope));
    }
    for index in [0, 3, 4, 8] {
        let mut data = valid.clone();
        data[index] ^= 1;
        assert_eq!(decode_envelope(&data, cap), Err(Error::Envelope));
    }
    for range in [4..8, 8..12] {
        let mut data = valid.clone();
        data[range].fill(0xff);
        assert_eq!(decode_envelope(&data, cap), Err(Error::Envelope));
    }
    let mut trailing = valid;
    trailing.push(3);
    assert_eq!(decode_envelope(&trailing, cap), Err(Error::Envelope));
    assert_eq!(encode_envelope(&[], &[1], cap), Err(Error::Envelope));
    assert_eq!(encode_envelope(&[1], &[], cap), Err(Error::Envelope));
}
