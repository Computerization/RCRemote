use rcremote::filetx::{checksum, checksum_with_progress, FILE_CHUNK};
use std::cell::Cell;
use std::io::{Cursor, ErrorKind, Read};

struct ObservedReader<'a> {
    bytes: &'a [u8],
    total_read: &'a Cell<u64>,
}

impl Read for ObservedReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.bytes.read(buffer)?;
        self.total_read.set(self.total_read.get() + count as u64);
        Ok(count)
    }
}

#[test]
fn download_preparation_reports_before_the_first_read() {
    let bytes: Vec<_> = (0..2 * FILE_CHUNK + 7).map(|i| (i % 251) as u8).collect();
    let legacy = checksum(&mut bytes.as_slice()).unwrap();
    let total_read = Cell::new(0);
    let mut reader = ObservedReader {
        bytes: &bytes,
        total_read: &total_read,
    };
    let mut reports = Vec::new();
    let prepared = checksum_with_progress(
        &mut reader,
        || false,
        |checked| {
            assert_eq!(checked, total_read.get());
            reports.push(checked);
            Ok(())
        },
    )
    .unwrap();

    assert_eq!(prepared, legacy);
    assert_eq!(
        reports,
        [0, FILE_CHUNK as u64, (2 * FILE_CHUNK) as u64, legacy.0]
    );
    println!(
        "bytes_read_at_first_progress={} bytes_read_after_preparation={}",
        reports[0],
        total_read.get()
    );
}

#[test]
fn download_preparation_cancel_stops_before_the_next_read() {
    for cancel_after in [0, FILE_CHUNK as u64] {
        let cancelled = Cell::new(false);
        let mut reader = Cursor::new(vec![0; FILE_CHUNK * 3]);
        let error = checksum_with_progress(
            &mut reader,
            || cancelled.get(),
            |checked| {
                cancelled.set(checked == cancel_after);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Interrupted);
        assert_eq!(reader.position(), cancel_after);
    }
}
