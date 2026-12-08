
use rcremote::filetx::{resolve_dest, sanitize_filename};
use std::path::Path;

#[test]
fn test_sanitize_rejects_traversal() {
    assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
    assert_eq!(sanitize_filename("..\\..\\windows\\system32\\evil.dll"), "evil.dll");
    assert_eq!(sanitize_filename("normal.txt"), "normal.txt");
    assert_eq!(sanitize_filename("a/b/c.txt"), "c.txt");
    assert_eq!(sanitize_filename("C:\\Windows\\notepad.exe"), "notepad.exe");
    assert_eq!(sanitize_filename(""), "unnamed");
    assert_eq!(sanitize_filename("..."), "unnamed");
    assert_eq!(sanitize_filename("con.txt"), "_con.txt");
    assert_eq!(sanitize_filename("NUL"), "_NUL");
    assert_eq!(sanitize_filename("bad<name>.txt"), "bad_name_.txt");
}

#[test]
fn test_resolve_dest_stays_inside() {
    let base = std::env::temp_dir().join("rcrtest_dest");
    let _ = std::fs::create_dir_all(&base);
    for evil in [
        "../escape.txt",
        "..\\escape.txt",
        "/abs/escape.txt",
        "a/../../escape.txt",
        "..%2fescape.txt",
    ] {
        let p = resolve_dest(&base, evil).expect("should resolve");
        let fname = p.file_name().unwrap().to_string_lossy().to_string();
        assert!(
            !fname.contains(".."),
            "sanitized name still contains .. : {fname} (input {evil})"
        );
        let canon_base = base.canonicalize().unwrap();
        if let Some(parent) = p.parent() {
            if let Ok(cp) = parent.canonicalize() {
                assert!(
                    cp.starts_with(&canon_base),
                    "escaped dest dir: {} for input {evil}",
                    p.display()
                );
            }
        }
    }
}

#[test]
fn test_crc_and_frame_roundtrip() {
    let data = b"RCRemote frame payload test data";
    let c = rcremote::util::crc32(data);
    assert_eq!(c, rcremote::util::crc32(data));
    assert_ne!(c, rcremote::util::crc32(b"other"));
    assert_eq!(rcremote::util::crc32(b"123456789"), 0xcbf4_3926);
}

#[test]
fn test_proto_roundtrip() {
    use rcremote::proto::*;
    let f = Frame::new(MsgType::MouseMove, 42, vec![1, 2, 3, 4]);
    let mut buf = Vec::new();
    f.encode(&mut buf);
    let (g, used) = decode(&buf).unwrap().unwrap();
    assert_eq!(used, buf.len());
    assert_eq!(g.msg_type, MsgType::MouseMove as u16);
    assert_eq!(g.seq, 42);
    assert_eq!(g.payload, vec![1, 2, 3, 4]);
}

#[test]
fn test_proto_rejects_bad_magic() {
    use rcremote::proto::*;
    let mut buf = Vec::new();
    Frame::new(MsgType::Ping, 0, vec![]).encode(&mut buf);
    buf[0] ^= 0xFF;
    assert!(decode(&buf).is_err());
}

#[test]
fn test_partial_frame_returns_none() {
    use rcremote::proto::*;
    let mut buf = Vec::new();
    Frame::new(MsgType::Ping, 0, vec![9; 100]).encode(&mut buf);
    let partial = &buf[..50];
    assert!(decode(partial).unwrap().is_none());
}

#[test]
fn test_dirty_tile_detection() {
    use rcremote::codec::{detect_dirty_tiles, TILE};
    let w = 128;
    let h = 128;
    let stride = w * 4;
    let a = vec![0u8; stride * h];
    let mut b = a.clone();
    // 修改第二个 tile 内一个像素
    let px = (TILE + 5) * 4 + (TILE + 5) * stride;
    b[px] = 255;
    let dirty = detect_dirty_tiles(&a, &b, stride, w, h, TILE);
    assert_eq!(dirty.len(), 1);
    assert_eq!(dirty[0].0, TILE);
    assert_eq!(dirty[0].1, TILE);
}

#[test]
fn capture_damage_matches_full_scan_with_overlapping_and_clipped_regions() {
    use rcremote::codec::{detect_dirty_tiles, detect_dirty_tiles_in_regions, TILE};

    let (width, height) = (141, 93);
    let stride = width * 4 + 16;
    let previous = vec![0; stride * height];
    let mut current = previous.clone();
    for (x, y) in [(0, 0), (65, 33), (140, 92)] {
        current[y * stride + x * 4] = 255;
    }
    let regions = [[-2, -3, 2, 2], [61, 30, 70, 34], [65, 12, 72, 45], [137, 91, 400, 120]];
    let full = detect_dirty_tiles(&previous, &current, stride, width, height, TILE);
    assert_eq!(full, vec![(0, 0, 64, 64), (64, 0, 64, 64), (128, 64, 13, 29)]);
    assert_eq!(
        detect_dirty_tiles_in_regions(&previous, &current, stride, width, height, TILE, &regions),
        full,
    );
    assert!(detect_dirty_tiles_in_regions(&previous, &previous, stride, width, height, TILE, &regions).is_empty());

    let resized = detect_dirty_tiles(&[], &current, stride, width, height, TILE);
    assert_eq!(detect_dirty_tiles_in_regions(&[], &current, stride, width, height, TILE, &regions), resized);
}

#[test]
fn test_rgb565_roundtrip_close() {
    use rcremote::codec::{bgra_to_rgb565, blit_tile_rgb565};
    // 单像素 BGRA -> 565 -> BGRA，误差应在 5bit/6bit 量化范围内
    let src = vec![200u8, 100, 50, 255];
    let mut rgb = Vec::new();
    bgra_to_rgb565(&src, 1, &mut rgb);
    let mut dst = vec![0u8; 4];
    blit_tile_rgb565(&mut dst, 4, 0, 0, 1, 1, &rgb).unwrap();
    assert!((dst[0] as i32 - 200).abs() <= 8, "B {} vs 200", dst[0]);
    assert!((dst[1] as i32 - 100).abs() <= 4, "G {} vs 100", dst[1]);
    assert!((dst[2] as i32 - 50).abs() <= 8, "R {} vs 50", dst[2]);
    assert_eq!(dst[3], 255);
}

#[test]
fn test_crypto_replay_rejected() {
    use rcremote::crypto::make_pair;
    let salt = [7u8; 16];
    let (mut srv_rx, _srv_tx) = make_pair("TOKEN-TEST", &salt, true);
    let (_cli_rx, mut cli_tx) = make_pair("TOKEN-TEST", &salt, false);
    let sealed = cli_tx.seal(b"hello", b"RCR");
    assert_eq!(srv_rx.open(&sealed, b"RCR").unwrap(), b"hello");
    // 重放同一个封包必须被拒绝（nonce 重用会导致 GCM 彻底失效）
    let err = srv_rx.open(&sealed, b"RCR");
    assert!(err.is_err(), "重放未被拒绝");
    assert!(err.unwrap_err().contains("重放"), "错误原因不是重放检测");
}

#[test]
fn test_crypto_wrong_token_fails() {
    use rcremote::crypto::make_pair;
    let salt = [1u8; 16];
    let (_rx1, mut tx1) = make_pair("TOKEN-A", &salt, false);
    let (mut rx2, _tx2) = make_pair("TOKEN-B", &salt, true);
    let sealed = tx1.seal(b"secret", b"RCR");
    assert!(rx2.open(&sealed, b"RCR").is_err(), "错误令牌却解密成功");
}

#[test]
fn test_crypto_direction_independent() {
    // 客户端与服务端必须能互通
    use rcremote::crypto::make_pair;
    let salt = [42u8; 16];
    let (mut srv_rx, mut srv_tx) = make_pair("SHARED", &salt, true);
    let (mut cli_rx, mut cli_tx) = make_pair("SHARED", &salt, false);
    let a = cli_tx.seal(b"from client", b"RCR");
    assert_eq!(srv_rx.open(&a, b"RCR").unwrap(), b"from client");
    let b = srv_tx.seal(b"from server", b"RCR");
    assert_eq!(cli_rx.open(&b, b"RCR").unwrap(), b"from server");
}

#[test]
fn test_token_format() {
    let t = rcremote::crypto::gen_token();
    assert_eq!(t.len(), 14, "token {t}");
    assert_eq!(t.chars().filter(|c| *c == '-').count(), 2);
    assert!(t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    // 两次生成不应相同
    assert_ne!(t, rcremote::crypto::gen_token());
}
