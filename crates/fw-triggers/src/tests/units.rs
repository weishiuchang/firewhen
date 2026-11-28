//! Pure parts: schedule arithmetic, the line codec, state detection.

use crate::schedule::Schedule;
use crate::stream::CutLines;
use chrono_tz::{Europe, UTC};
use std::time::Duration;
use tokio_util::bytes::BytesMut;
use tokio_util::codec::Decoder;

fn at(s: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(s).expect("rfc3339").timestamp_millis()
}

#[test]
fn cron_next_due_in_time_zone() {
    let s = Schedule::cron("0 9 * * 1-5", Europe::London).unwrap();
    // Friday after 9:00 → Monday 09:00 GMT.
    assert_eq!(s.next_after(at("2026-11-27T10:00:00Z")).unwrap(), Some(at("2026-11-30T09:00:00Z")));
    // Summer time: 09:00 BST is 08:00Z.
    assert_eq!(s.next_after(at("2026-07-01T00:00:00Z")).unwrap(), Some(at("2026-07-01T08:00:00Z")));
    // Strictly after: at the due time itself, the next one is the next weekday.
    assert_eq!(s.next_after(at("2026-07-01T08:00:00Z")).unwrap(), Some(at("2026-07-02T08:00:00Z")));
    assert_eq!(s.latest_at_or_before(at("2026-07-01T08:30:00Z")), Some(at("2026-07-01T08:00:00Z")));
    assert_eq!(s.first(at("2026-07-01T00:00:00Z")).unwrap(), Some(at("2026-07-01T08:00:00Z")));
}

#[test]
fn cron_with_seconds_and_sub_second_times() {
    let s = Schedule::cron("*/15 * * * * *", UTC).unwrap();
    assert_eq!(
        s.next_after(at("2026-11-26T12:00:07.500Z")).unwrap(),
        Some(at("2026-11-26T12:00:15Z"))
    );
    assert_eq!(
        s.next_after(at("2026-11-26T12:00:14.999Z")).unwrap(),
        Some(at("2026-11-26T12:00:15Z"))
    );
    assert_eq!(s.next_after(at("2026-11-26T12:00:15Z")).unwrap(), Some(at("2026-11-26T12:00:30Z")));
    assert_eq!(
        s.next_after(at("2026-11-26T12:00:15.001Z")).unwrap(),
        Some(at("2026-11-26T12:00:30Z"))
    );
    assert!(Schedule::cron("not a cron", UTC).is_err());
}

#[test]
fn every_and_at_arithmetic() {
    let s = Schedule::every(Duration::from_secs(10), 1_000);
    assert_eq!(s.first(1_000).unwrap(), Some(11_000));
    assert_eq!(s.next_after(11_000).unwrap(), Some(21_000));
    assert_eq!(s.next_after(25_000).unwrap(), Some(31_000));
    assert_eq!(s.latest_at_or_before(25_000), Some(21_000));
    assert_eq!(Schedule::every(Duration::from_micros(10), 0).next_after(0).unwrap(), Some(1));

    let a = Schedule::At(5_000);
    assert_eq!(a.first(4_000).unwrap(), Some(5_000));
    assert_eq!(a.first(5_000).unwrap(), None, "an `at` in the past at start never fires");
    assert_eq!(a.next_after(5_000).unwrap(), None);
}

#[test]
fn after_jump_recomputes() {
    // Clock went back 3 h: an `every 1h` due 4 h away is re-anchored to now + 1 h.
    let mut s = Schedule::every(Duration::from_secs(3600), 0);
    assert_eq!(s.after_jump(1_000, Some(4 * 3_600_000)).unwrap(), Some(1_000 + 3_600_000));
    assert_eq!(s.next_after(1_000 + 3_600_000).unwrap(), Some(1_000 + 2 * 3_600_000));
    // A due time already passed is left for the missed-time handling.
    assert_eq!(s.after_jump(10_000_000, Some(5_000)).unwrap(), Some(5_000));

    // Cron: after going back, tomorrow 09:00 becomes today 09:00.
    let mut c = Schedule::cron("0 9 * * *", UTC).unwrap();
    let today = at("2026-11-26T09:00:00Z");
    let tomorrow = at("2026-11-27T09:00:00Z");
    assert_eq!(c.after_jump(at("2026-11-26T08:55:00Z"), Some(tomorrow)).unwrap(), Some(today));
    assert_eq!(c.after_jump(at("2026-11-26T08:55:00Z"), None).unwrap(), None);
}

fn decode_all(codec: &mut CutLines, chunks: &[&[u8]]) -> Vec<String> {
    let mut buf = BytesMut::new();
    let mut out = Vec::new();
    for c in chunks {
        buf.extend_from_slice(c);
        while let Some(line) = codec.decode(&mut buf).unwrap() {
            out.push(line);
        }
    }
    while let Some(line) = codec.decode_eof(&mut buf).unwrap() {
        out.push(line);
    }
    out
}

#[test]
fn lines_split_across_chunks_and_crlf() {
    let mut c = CutLines::new(64);
    assert_eq!(
        decode_all(&mut c, &[b"he", b"llo\r\nwor", b"ld\n\nlast"]),
        ["hello", "world", "", "last"]
    );
}

#[test]
fn long_lines_are_cut_and_the_rest_dropped() {
    let mut c = CutLines::new(4);
    assert_eq!(decode_all(&mut c, &[b"abcdefg", b"hij\nxy\n"]), ["abcd", "xy"]);
    // Exactly the limit is not cut.
    let mut c = CutLines::new(4);
    assert_eq!(decode_all(&mut c, &[b"abcd\nef\n"]), ["abcd", "ef"]);
    // A cut never splits a UTF-8 character.
    let mut c = CutLines::new(4);
    assert_eq!(decode_all(&mut c, &["abcé-rest\nok\n".as_bytes()]), ["abc", "ok"]);
    // An unterminated over-long tail at EOF is dropped after its cut part.
    let mut c = CutLines::new(4);
    assert_eq!(decode_all(&mut c, &[b"abcdefgh"]), ["abcd"]);
}
