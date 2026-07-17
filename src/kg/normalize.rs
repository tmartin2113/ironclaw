use chrono::{DateTime, NaiveDate, TimeZone, Utc};

use crate::kg::types::KgError;

/// Lowercase, alphanumeric runs joined by `_`, apostrophes stripped.
pub fn slugify(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| *c != '\'' && *c != '\u{2019}')
        .collect();
    let mut slug = String::with_capacity(cleaned.len());
    let mut last_was_sep = true;
    for c in cleaned.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
            last_was_sep = false;
        } else if !last_was_sep {
            slug.push('_');
            last_was_sep = true;
        }
    }
    while slug.ends_with('_') {
        slug.pop();
    }
    slug
}

/// Accepts RFC3339, `YYYY-MM-DD`, `YYYY-MM`, `YYYY`; partial dates become the
/// first instant of the period. Everything is converted to UTC.
pub fn normalize_timestamp(raw: &str) -> Result<DateTime<Utc>, KgError> {
    let raw = raw.trim();
    let err = |reason: &str| KgError::InvalidTimestamp {
        raw: raw.to_string(),
        reason: reason.to_string(),
    };

    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Ok(dt.with_timezone(&Utc));
    }
    let date = match raw.len() {
        10 => NaiveDate::parse_from_str(raw, "%Y-%m-%d").map_err(|e| err(&e.to_string()))?,
        7 => NaiveDate::parse_from_str(&format!("{raw}-01"), "%Y-%m-%d")
            .map_err(|e| err(&e.to_string()))?,
        4 => NaiveDate::parse_from_str(&format!("{raw}-01-01"), "%Y-%m-%d")
            .map_err(|e| err(&e.to_string()))?,
        _ => return Err(err("unrecognized format")),
    };
    let naive = date
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| err("invalid time"))?;
    Ok(Utc.from_utc_datetime(&naive))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_basics() {
        assert_eq!(slugify("Prime Box"), "prime_box");
        assert_eq!(slugify("  qwen3.6:27b "), "qwen3_6_27b");
        assert_eq!(slugify("O'Brien's Lab"), "obriens_lab");
    }

    #[test]
    fn timestamps_normalize_to_utc_rfc3339() {
        assert_eq!(
            normalize_timestamp("2026-05").unwrap().to_rfc3339(),
            "2026-05-01T00:00:00+00:00"
        );
        assert_eq!(
            normalize_timestamp("2026-05-15").unwrap().to_rfc3339(),
            "2026-05-15T00:00:00+00:00"
        );
        assert!(
            normalize_timestamp("2026-07-16T21:00:00-05:00")
                .unwrap()
                .to_rfc3339()
                .starts_with("2026-07-17T02:00:00")
        );
        assert!(normalize_timestamp("not a date").is_err());
    }
}
