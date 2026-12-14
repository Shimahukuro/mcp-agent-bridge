use super::{resume_deadline, utc_string};

#[test]
fn stored_deadlines_keep_legacy_leap_second_arithmetic() {
    for (start, days, expected) in [
        ("2016-12-31T23:59:60.123Z", 1, "2017-01-01T23:59:59.123Z"),
        ("2000-02-28T00:00:60.009Z", 2, "2000-03-01T00:00:59.009Z"),
        ("2024-02-28T11:22:33.456Z", 1, "2024-02-29T11:22:33.456Z"),
        ("0001-01-01T00:00:00.000Z", 1, "0001-01-02T00:00:00.000Z"),
        ("9999-12-30T23:59:60.999Z", 1, "9999-12-31T23:59:59.999Z"),
        ("1969-12-31T23:59:59.999Z", 1, "1970-01-01T23:59:59.999Z"),
    ] {
        assert_eq!(
            utc_string(resume_deadline(days, Some(start)).unwrap()),
            expected
        );
    }
}

#[test]
fn stored_leap_seconds_keep_each_possible_millisecond() {
    for millisecond in 0..=999 {
        let stored = format!("2016-12-31T23:59:60.{millisecond:03}Z");
        let expected = format!("2017-01-01T23:59:59.{millisecond:03}Z");
        assert_eq!(
            utc_string(resume_deadline(1, Some(&stored)).unwrap()),
            expected,
            "{stored}"
        );
    }
}

#[test]
fn stored_deadlines_reject_noncanonical_input_and_out_of_range_results() {
    for input in [
        None,
        Some("0000-12-31T00:00:00.000Z"),
        Some("1999-02-29T00:00:00.000Z"),
        Some("2024-01-01T00:00:61.000Z"),
        Some("2024-01-01T00:00:60Z"),
        Some("2024-01-01T00:00:60.0000Z"),
        Some("2024-01-01T00:00:60.000+00:00"),
        Some("2024-01-01T00:00:60.000z"),
        Some("2024-01-01T00:00:00.0000Z"),
        Some("2024-01-01T00:00:00.000+00:00"),
        Some("2024-01-01T00:00:00.000z"),
        Some("2024-01-01 00:00:00.000Z"),
        Some("9999-12-31T00:00:00.000Z"),
    ] {
        assert!(resume_deadline(1, input).is_err(), "{input:?}");
    }

    let start = Some("2000-01-01T00:00:00.000Z");
    assert!(resume_deadline(0, start).is_err());
    assert_eq!(
        utc_string(resume_deadline(36_500, start).unwrap()),
        "2099-12-07T00:00:00.000Z"
    );
    assert!(resume_deadline(36_501, start).is_err());
}
