use std::time::Duration;

#[derive(Clone, Copy)]
pub(super) enum DurationUnit {
    Milliseconds,
    Seconds,
    Minutes,
}

pub(super) fn parse_duration(value: &str, bare_unit: DurationUnit) -> Result<Duration, String> {
    let (number, unit) = ["ms", "s", "m", "h"]
        .into_iter()
        .find_map(|suffix| value.strip_suffix(suffix).map(|number| (number, Some(suffix))))
        .unwrap_or((value, None));

    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!(
            "invalid duration '{value}': expected an unsigned integer with an optional \
             ms, s, m, or h suffix"
        ));
    }

    let amount = number
        .parse::<u64>()
        .map_err(|_| format!("duration '{value}' is too large"))?;

    match unit {
        Some("ms") => Ok(Duration::from_millis(amount)),
        Some("s") => Ok(Duration::from_secs(amount)),
        Some("m") => amount
            .checked_mul(60)
            .map(Duration::from_secs)
            .ok_or_else(|| format!("duration '{value}' is too large")),
        Some("h") => amount
            .checked_mul(3_600)
            .map(Duration::from_secs)
            .ok_or_else(|| format!("duration '{value}' is too large")),
        None => match bare_unit {
            DurationUnit::Milliseconds => Ok(Duration::from_millis(amount)),
            DurationUnit::Seconds => Ok(Duration::from_secs(amount)),
            DurationUnit::Minutes => amount
                .checked_mul(60)
                .map(Duration::from_secs)
                .ok_or_else(|| format!("duration '{value}' is too large")),
        },
        Some(_) => Err(format!("invalid duration suffix in '{value}'")),
    }
}

pub(super) fn parse_duration_seconds(
    value: &str,
    bare_unit: DurationUnit,
) -> Result<u64, String> {
    let duration = parse_duration(value, bare_unit)?;
    if duration.subsec_nanos() != 0 {
        return Err(format!(
            "duration '{value}' cannot be represented as a whole number of seconds"
        ));
    }
    Ok(duration.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bare_values_in_the_legacy_unit() {
        assert_eq!(
            parse_duration("7", DurationUnit::Milliseconds),
            Ok(Duration::from_millis(7))
        );
        assert_eq!(parse_duration("7", DurationUnit::Seconds), Ok(Duration::from_secs(7)));
        assert_eq!(
            parse_duration("7", DurationUnit::Minutes),
            Ok(Duration::from_secs(420))
        );
    }

    #[test]
    fn parses_explicit_units() {
        assert_eq!(
            parse_duration("500ms", DurationUnit::Seconds),
            Ok(Duration::from_millis(500))
        );
        assert_eq!(
            parse_duration("30s", DurationUnit::Minutes),
            Ok(Duration::from_secs(30))
        );
        assert_eq!(
            parse_duration("5m", DurationUnit::Seconds),
            Ok(Duration::from_secs(300))
        );
        assert_eq!(
            parse_duration("1h", DurationUnit::Milliseconds),
            Ok(Duration::from_secs(3_600))
        );
    }

    #[test]
    fn rejects_invalid_durations() {
        for value in ["", "-1s", "1.5m", "4m25s", "30x", "abc", "ms", "1 s", "1MS"] {
            assert!(parse_duration(value, DurationUnit::Seconds).is_err(), "{value}");
        }
        assert!(parse_duration("18446744073709551615h", DurationUnit::Seconds).is_err());
    }

    #[test]
    fn slot_duration_requires_whole_seconds() {
        assert_eq!(parse_duration_seconds("2m", DurationUnit::Seconds), Ok(120));
        assert!(parse_duration_seconds("500ms", DurationUnit::Seconds).is_err());
    }
}