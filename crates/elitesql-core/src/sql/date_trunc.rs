//! `date_trunc('unit', column [, 'offset'])`: the start of the hour, day,
//! week, month... a value falls in, for GROUP BY over time.
//!
//! The offset says where days begin. It is a fixed difference from UTC and
//! not a zone name: the engine ships no time zone database, and guessing at
//! daylight saving rules would misplace rows silently.

use crate::error::{Error, Result};
use crate::value::{days_from_ymd, ymd_from_days, ColumnType, Value};

const MINUTE: i64 = 60_000_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DateUnit {
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
}

impl DateUnit {
    const ALL: [(&'static str, DateUnit); 7] = [
        ("minute", DateUnit::Minute),
        ("hour", DateUnit::Hour),
        ("day", DateUnit::Day),
        ("week", DateUnit::Week),
        ("month", DateUnit::Month),
        ("quarter", DateUnit::Quarter),
        ("year", DateUnit::Year),
    ];

    fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find(|(known, _)| known.eq_ignore_ascii_case(name))
            .map(|(_, unit)| *unit)
    }

    fn name(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(_, unit)| *unit == self)
            .map(|(name, _)| *name)
            .expect("every unit is listed")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DateTrunc {
    unit: DateUnit,
    /// Local time minus UTC, in minutes; None when the query gave no offset.
    offset: Option<i32>,
}

impl DateTrunc {
    /// Reads the literal arguments. The error is the message alone, so the
    /// parser can add the position.
    pub(crate) fn parse(unit: &str, offset: Option<&str>) -> std::result::Result<Self, String> {
        let unit = DateUnit::parse(unit).ok_or_else(|| {
            format!(
                "date_trunc does not know the unit '{unit}'; use minute, hour, day, week, month, quarter or year"
            )
        })?;
        let offset = match offset {
            None => None,
            Some(text) => Some(parse_offset(text).ok_or_else(|| {
                format!(
                    "date_trunc expects a fixed offset such as '-05:00', '+01:00' or 'UTC', not '{text}'; time zone names are not supported"
                )
            })?),
        };
        Ok(Self { unit, offset })
    }

    pub(crate) fn validate(&self, column: &str, ty: ColumnType) -> Result<()> {
        match ty {
            ColumnType::Timestamp => Ok(()),
            ColumnType::Date if self.offset.is_some() => Err(Error::Sql(format!(
                "date_trunc on the date column '{column}' takes no offset: a date is not an instant"
            ))),
            ColumnType::Date if matches!(self.unit, DateUnit::Minute | DateUnit::Hour) => {
                Err(Error::Sql(format!(
                    "date_trunc('{}') needs a timestamp column; '{column}' is a date",
                    self.unit.name()
                )))
            }
            ColumnType::Date => Ok(()),
            other => Err(Error::Sql(format!(
                "date_trunc requires a timestamp or date column, '{column}' is {other}"
            ))),
        }
    }

    /// Keeps the type: a timestamp gives the instant its bucket starts, a
    /// date gives a date, NULL gives NULL.
    pub(crate) fn apply(&self, value: &Value) -> Result<Value> {
        match value {
            Value::Null => Ok(Value::Null),
            Value::Date(days) => Ok(Value::Date(self.first_day(*days)?)),
            Value::Timestamp(micros) => {
                let shift = i64::from(self.offset.unwrap_or(0)) * MINUTE;
                let local = micros.checked_add(shift).ok_or_else(out_of_range)?;
                let start = match self.unit {
                    DateUnit::Minute => local.div_euclid(MINUTE).checked_mul(MINUTE),
                    DateUnit::Hour => local.div_euclid(HOUR).checked_mul(HOUR),
                    _ => {
                        // i64 microseconds span about 107 million days.
                        let day = local.div_euclid(DAY) as i32;
                        i64::from(self.first_day(day)?).checked_mul(DAY)
                    }
                };
                start
                    .and_then(|start| start.checked_sub(shift))
                    .map(Value::Timestamp)
                    .ok_or_else(out_of_range)
            }
            other => Err(Error::Sql(format!(
                "date_trunc requires a timestamp or date, got {other:?}"
            ))),
        }
    }

    fn first_day(&self, days: i32) -> Result<i32> {
        match self.unit {
            DateUnit::Minute | DateUnit::Hour | DateUnit::Day => Ok(days),
            // 1970-01-01 was a Thursday; ISO weeks start on Monday.
            DateUnit::Week => days
                .checked_sub((i64::from(days) + 3).rem_euclid(7) as i32)
                .ok_or_else(out_of_range),
            DateUnit::Month | DateUnit::Quarter | DateUnit::Year => {
                let (year, month, _) = ymd_from_days(days);
                let first = match self.unit {
                    DateUnit::Month => month,
                    DateUnit::Quarter => (month - 1) / 3 * 3 + 1,
                    _ => 1,
                };
                days_from_ymd(year, first, 1).ok_or_else(out_of_range)
            }
        }
    }

    /// The call as SQL, for EXPLAIN and error messages.
    pub(crate) fn describe(&self, column: &str) -> String {
        let unit = self.unit.name();
        match self.offset {
            None => format!("date_trunc('{unit}', {column})"),
            Some(minutes) => format!(
                "date_trunc('{unit}', {column}, '{}{:02}:{:02}')",
                if minutes < 0 { '-' } else { '+' },
                minutes.abs() / 60,
                minutes.abs() % 60
            ),
        }
    }
}

fn out_of_range() -> Error {
    Error::Sql("date_trunc: the value is outside the supported calendar".into())
}

/// `UTC`, `Z`, `+HH`, `-HH` or `±HH:MM`, up to 14 hours either way.
fn parse_offset(text: &str) -> Option<i32> {
    if text.eq_ignore_ascii_case("utc") || text.eq_ignore_ascii_case("z") {
        return Some(0);
    }
    let (sign, rest) = match text.as_bytes().first()? {
        b'+' => (1, &text[1..]),
        b'-' => (-1, &text[1..]),
        _ => return None,
    };
    let (hours, minutes) = rest.split_once(':').unwrap_or((rest, "00"));
    let two = |part: &str| -> Option<i32> {
        (part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse().ok())
            .flatten()
    };
    let (hours, minutes) = (two(hours)?, two(minutes)?);
    let total = hours * 60 + minutes;
    (minutes < 60 && total <= 14 * 60).then_some(sign * total)
}
