use rcremote::filetx::{checksum_with_progress, FILE_CHUNK};
use std::cell::Cell;
use std::io::{Cursor, ErrorKind};

#[test]
fn download_preparation_reports_bytes_without_changing_the_offer_checksum() {
    let bytes: Vec<_> = (0..2 * FILE_CHUNK + 7).map(|i| (i % 251) as u8).collect();
    let crc = bytes.chunks(FILE_CHUNK).fold(0u32, |crc, part| {
        crc.rotate_left(5) ^ rcremote::util::crc32(part)
    });
    let mut reports = Vec::new();
    let offer = checksum_with_progress(&mut bytes.as_slice(), || false, |n| {
        reports.push(n);
        Ok(())
    }).unwrap();
    assert_eq!(offer, (bytes.len() as u64, crc));
    assert_eq!(reports, [0, FILE_CHUNK as u64, (2 * FILE_CHUNK) as u64, offer.0]);
}

#[test]
fn cancelled_download_stops_hashing_before_the_next_block() {
    let cancelled = Cell::new(false);
    let mut file = Cursor::new(vec![0; FILE_CHUNK * 3]);
    let error = checksum_with_progress(&mut file, || cancelled.get(), |n| {
        cancelled.set(n != 0);
        Ok(())
    }).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Interrupted);
    assert_eq!(file.position(), FILE_CHUNK as u64);
}
