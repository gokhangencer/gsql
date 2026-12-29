//! Formats SQL Server values as text, following SSMS conventions.

use std::fmt::Write;

use tiberius::{ColumnData, ColumnType, numeric::Numeric, time::Time};

/// Appends the value to `out`. Returns false for NULL.
pub fn write_value(out: &mut String, value: &ColumnData<'_>, ty: ColumnType) -> bool {
    // Writing to a String cannot fail, so the results are ignored throughout.
    macro_rules! put {
        ($v:expr, $($fmt:tt)+) => { match $v { Some(_) => { let _ = write!(out, $($fmt)+); true } None => false } };
    }
    match value {
        ColumnData::U8(v) => put!(v, "{}", v.unwrap()),
        ColumnData::I16(v) => put!(v, "{}", v.unwrap()),
        ColumnData::I32(v) => put!(v, "{}", v.unwrap()),
        ColumnData::I64(v) => put!(v, "{}", v.unwrap()),
        ColumnData::Bit(v) => put!(v, "{}", v.unwrap() as u8),
        ColumnData::Guid(v) => put!(v, "{:X}", v.unwrap()),
        ColumnData::F64(Some(v)) if matches!(ty, ColumnType::Money | ColumnType::Money4) => {
            let _ = write!(out, "{v:.4}");
            true
        }
        ColumnData::F32(Some(v)) => float(out, format_args!("{v:?}")),
        ColumnData::F64(Some(v)) => float(out, format_args!("{v:?}")),
        ColumnData::String(Some(v)) => text(out, v),
        ColumnData::Xml(Some(v)) => text(out, &v.to_string()),
        ColumnData::Numeric(Some(v)) => numeric(out, *v),
        ColumnData::Binary(Some(bytes)) => {
            super::push_hex(out, bytes);
            true
        }
        ColumnData::DateTime(Some(v)) => {
            date(out, v.days() as i64 + DAYS_TO_1900);
            // Stored in 1/300 s, displayed rounded to .000, .003 or .007.
            let ms = (v.seconds_fragments() as u64 * 10 + 1) / 3;
            out.push(' ');
            time(out, ms, 3)
        }
        ColumnData::SmallDateTime(Some(v)) => {
            date(out, v.days() as i64 + DAYS_TO_1900);
            out.push(' ');
            // Despite its name, the driver field holds minutes since midnight.
            time(out, v.seconds_fragments() as u64 * 60, 0)
        }
        ColumnData::Date(Some(v)) => date(out, v.days() as i64),
        ColumnData::Time(Some(v)) => time(out, v.increments(), v.scale()),
        ColumnData::DateTime2(Some(v)) => {
            date(out, v.date().days() as i64);
            out.push(' ');
            time(out, v.time().increments(), v.time().scale())
        }
        ColumnData::DateTimeOffset(Some(v)) => {
            // The wire value is UTC; show local time plus the offset like the server does.
            let utc = v.datetime2();
            let t: Time = utc.time();
            let unit = 10i64.pow(t.scale() as u32);
            let day = 86_400 * unit;
            let local = t.increments() as i64 + v.offset() as i64 * 60 * unit;
            date(out, utc.date().days() as i64 + local.div_euclid(day));
            out.push(' ');
            time(out, local.rem_euclid(day) as u64, t.scale());
            let offset = v.offset().unsigned_abs();
            let sign = if v.offset() < 0 { '-' } else { '+' };
            let _ = write!(out, " {sign}{:02}:{:02}", offset / 60, offset % 60);
            true
        }
        _ => false,
    }
}

pub fn is_numeric(ty: ColumnType) -> bool {
    use ColumnType::*;
    matches!(
        ty,
        Int1 | Int2 | Int4 | Int8 | Intn | Float4 | Float8 | Floatn | Money | Money4 | Decimaln | Numericn
    )
}

/// Days from 0001-01-01 to 1900-01-01.
const DAYS_TO_1900: i64 = 693_595;

fn text(out: &mut String, value: &str) -> bool {
    out.push_str(value);
    true
}

fn float(out: &mut String, value: std::fmt::Arguments<'_>) -> bool {
    let _ = out.write_fmt(value);
    if out.ends_with(".0") {
        out.truncate(out.len() - 2);
    }
    true
}

fn numeric(out: &mut String, value: Numeric) -> bool {
    let scale = value.scale() as usize;
    let digits = value.value().unsigned_abs();
    if value.value() < 0 {
        out.push('-');
    }
    if scale == 0 {
        let _ = write!(out, "{digits}");
    } else {
        let unit = 10u128.pow(scale as u32);
        let _ = write!(out, "{}.{:0scale$}", digits / unit, digits % unit);
    }
    true
}

/// `days` counts from 0001-01-01 in the proleptic Gregorian calendar.
fn date(out: &mut String, days: i64) -> bool {
    // Civil-from-days with years starting in March, so leap days fall at the end of a year.
    let z = days + 306;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let _ = write!(out, "{year:04}-{month:02}-{day:02}");
    true
}

/// `ticks` counts units of 10^-scale seconds since midnight.
fn time(out: &mut String, ticks: u64, scale: u8) -> bool {
    let unit = 10u64.pow(scale as u32);
    let (secs, fraction) = (ticks / unit, ticks % unit);
    let _ = write!(out, "{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60);
    if scale > 0 {
        let _ = write!(out, ".{fraction:0width$}", width = scale as usize);
    }
    true
}
