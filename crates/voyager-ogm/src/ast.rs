//! 32-bit Integer Handle Memory Arena and AST node definitions.

use crate::error::{Error, Result};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use std::fmt;

/// Lightweight 32-bit handle referencing an AST node inside [`QueryAstArena`].
///
/// Using a 32-bit index avoids 64-bit pointer indirection overhead,
/// prevents reference cycles, and guarantees cache-local contiguous packing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[repr(transparent)]
pub struct NodeHandle(pub u32);

impl NodeHandle {
    /// Sentinel null handle indicating no node or absent relationship.
    pub const NULL: Self = Self(u32::MAX);

    /// Checks whether this handle is the sentinel null handle.
    #[inline(always)]
    pub const fn is_null(self) -> bool {
        self.0 == u32::MAX
    }

    /// Returns the raw 32-bit integer offset.
    #[inline(always)]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

impl fmt::Display for NodeHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_null() {
            write!(f, "NodeHandle(NULL)")
        } else {
            write!(f, "NodeHandle(#{})", self.0)
        }
    }
}

/// Traversal direction for relationship edge patterns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum Direction {
    /// Outgoing edge: `(a)-[r]->(b)`
    Outgoing,
    /// Incoming edge: `(a)<-[r]-(b)`
    Incoming,
    /// Undirected edge: `(a)-[r]-(b)`
    Undirected,
}

impl fmt::Display for Direction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Outgoing => write!(f, "->"),
            Self::Incoming => write!(f, "<-"),
            Self::Undirected => write!(f, "-"),
        }
    }
}

/// Path traversal search mode (ISO/IEC 39075:2024 GQL).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum PathMode {
    /// Standard / Default traversal without explicit path mode modifier.
    #[default]
    None,
    /// WALK traversal mode (allows repeated nodes and relationships).
    Walk,
    /// TRAIL traversal mode (allows repeated nodes, but forbids duplicate relationships).
    Trail,
    /// SIMPLE traversal mode (forbids repeated nodes, except when start and end nodes are identical).
    Simple,
    /// ACYCLIC traversal mode (strictly forbids repeated nodes and cycles).
    Acyclic,
}

impl PathMode {
    /// Returns the uppercase keyword string representation.
    #[inline]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "",
            Self::Walk => "WALK",
            Self::Trail => "TRAIL",
            Self::Simple => "SIMPLE",
            Self::Acyclic => "ACYCLIC",
        }
    }
}

impl fmt::Display for PathMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Unary operators for boolean negation, arithmetic inversion, and null checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum UnaryOp {
    /// Logical NOT (`NOT`)
    Not,
    /// Arithmetic negation (`-`)
    Neg,
    /// IS NULL check (`IS NULL`)
    IsNull,
    /// IS NOT NULL check (`IS NOT NULL`)
    IsNotNull,
}

impl fmt::Display for UnaryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Not => write!(f, "NOT"),
            Self::Neg => write!(f, "-"),
            Self::IsNull => write!(f, "IS NULL"),
            Self::IsNotNull => write!(f, "IS NOT NULL"),
        }
    }
}

/// Binary operators for filters and arithmetic expressions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum BinaryOp {
    /// Equality (`=`)
    Eq,
    /// Inequality (`!=` or `<>`)
    Neq,
    /// Less than (`<`)
    Lt,
    /// Less than or equal (`<=`)
    Lte,
    /// Greater than (`>`)
    Gt,
    /// Greater than or equal (`>=`)
    Gte,
    /// Membership test (`IN`)
    In,
    /// Non-membership test (`NOT IN`)
    NotIn,
    /// String contains substring (`CONTAINS`)
    Contains,
    /// String starts with prefix (`STARTS WITH`)
    StartsWith,
    /// String ends with suffix (`ENDS WITH`)
    EndsWith,
    /// Regular expression match (`=~`)
    RegexMatch,
    /// Logical conjunction (`AND`)
    And,
    /// Logical disjunction (`OR`)
    Or,
    /// Logical exclusion (`XOR`)
    Xor,
    /// Addition (`+`)
    Add,
    /// String concatenation (`||`)
    Concat,
    /// Subtraction (`-`)
    Sub,
    /// Multiplication (`*`)
    Mul,
    /// Division (`/`)
    Div,
    /// Modulo / Remainder (`%`)
    Mod,
}

impl fmt::Display for BinaryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Eq => write!(f, "="),
            Self::Neq => write!(f, "<>"),
            Self::Lt => write!(f, "<"),
            Self::Lte => write!(f, "<="),
            Self::Gt => write!(f, ">"),
            Self::Gte => write!(f, ">="),
            Self::In => write!(f, "IN"),
            Self::NotIn => write!(f, "NOT IN"),
            Self::Contains => write!(f, "CONTAINS"),
            Self::StartsWith => write!(f, "STARTS WITH"),
            Self::EndsWith => write!(f, "ENDS WITH"),
            Self::RegexMatch => write!(f, "=~"),
            Self::And => write!(f, "AND"),
            Self::Or => write!(f, "OR"),
            Self::Xor => write!(f, "XOR"),
            Self::Add => write!(f, "+"),
            Self::Concat => write!(f, "||"),
            Self::Sub => write!(f, "-"),
            Self::Mul => write!(f, "*"),
            Self::Div => write!(f, "/"),
            Self::Mod => write!(f, "%"),
        }
    }
}

/// Literal values representable in AST query nodes and parameter maps.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum LiteralValue {
    /// Null literal
    Null,
    /// Boolean literal (`true` / `false`)
    Bool(bool),
    /// 64-bit integer literal
    Int64(i64),
    /// 64-bit floating point literal
    Float64(f64),
    /// String literal
    String(String),
    /// Parameter placeholder (e.g. `$limit` or `:limit`)
    ParameterRef(String),
    /// Array/List of literal values
    List(Vec<LiteralValue>),
    /// Key-value property map literal
    Map(Vec<(String, LiteralValue)>),
    /// ISO-8601 calendar date: `YYYY-MM-DD`
    Date(String),
    /// ISO-8601 zoned date-time: `YYYY-MM-DDTHH:MM:SS[.fff](Z|+HH:MM|-HH:MM)`
    DateTime(String),
    /// ISO-8601 local date-time without an offset: `YYYY-MM-DDTHH:MM:SS[.fff]`
    LocalDateTime(String),
    /// ISO-8601 zoned time: `HH:MM:SS[.fff](Z|+HH:MM|-HH:MM)`
    Time(String),
    /// ISO-8601 local time without an offset: `HH:MM:SS[.fff]`
    LocalTime(String),
    /// ISO-8601 duration: `[-]P[nY][nM][nW][nD][T[nH][nM][nS]]`
    Duration(String),
    /// 2D spatial point (SRID 4326 WGS-84 or 7203 Cartesian; x=lon/x, y=lat/y)
    Point2D {
        /// Spatial Reference System Identifier (4326 WGS-84 or 7203 Cartesian)
        srid: u32,
        /// Longitude (WGS-84) or X coordinate (Cartesian)
        x: f64,
        /// Latitude (WGS-84) or Y coordinate (Cartesian)
        y: f64,
    },
    /// 3D spatial point (SRID 4979 WGS-84 3D or 9157 Cartesian 3D; z=height/z)
    Point3D {
        /// Spatial Reference System Identifier (4979 WGS-84 3D or 9157 Cartesian 3D)
        srid: u32,
        /// Longitude (WGS-84) or X coordinate (Cartesian)
        x: f64,
        /// Latitude (WGS-84) or Y coordinate (Cartesian)
        y: f64,
        /// Height (WGS-84) or Z coordinate (Cartesian)
        z: f64,
    },
}

impl LiteralValue {
    /// Validates the syntax and coordinate ranges of a typed literal.
    ///
    /// Scalar, parameter, list and map literals are always valid here; their
    /// payloads are validated by the caller that built them. Temporal literals
    /// must use ISO-8601 syntax, and spatial literals must use one of the four
    /// supported SRIDs with finite coordinates inside the WGS-84 bounds.
    pub fn validate(&self) -> std::result::Result<(), String> {
        match self {
            Self::Date(value) => validate_iso_date(value),
            Self::DateTime(value) => validate_iso_datetime(value, true),
            Self::LocalDateTime(value) => validate_iso_datetime(value, false),
            Self::Time(value) => validate_iso_time(value, true),
            Self::LocalTime(value) => validate_iso_time(value, false),
            Self::Duration(value) => parse_iso_duration(value).map(|_| ()).ok_or_else(|| {
                format!(
                    "Invalid duration literal '{value}': expected ISO-8601 such as 'P1Y2M3DT4H5M6S'"
                )
            }),
            Self::Point2D { srid, x, y } => validate_point(*srid, *x, *y, None),
            Self::Point3D { srid, x, y, z } => validate_point(*srid, *x, *y, Some(*z)),
            Self::List(items) => items.iter().try_for_each(Self::validate),
            Self::Map(entries) => entries.iter().try_for_each(|(_, value)| value.validate()),
            _ => Ok(()),
        }
    }
}

fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "\\'"))
}

impl fmt::Display for LiteralValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => write!(f, "null"),
            Self::Bool(b) => write!(f, "{b}"),
            Self::Int64(i) => write!(f, "{i}"),
            Self::Float64(fl) => write!(f, "{fl}"),
            Self::String(s) => write!(f, "'{}'", s.replace('\'', "\\'")),
            Self::ParameterRef(p) => write!(f, "{p}"),
            Self::List(l) => {
                write!(f, "[")?;
                for (i, item) in l.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{item}")?;
                }
                write!(f, "]")
            }
            Self::Map(m) => {
                write!(f, "{{")?;
                for (i, (k, v)) in m.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                write!(f, "}}")
            }
            Self::Date(value) => write!(f, "date({})", quoted(value)),
            Self::DateTime(value) => write!(f, "datetime({})", quoted(value)),
            Self::LocalDateTime(value) => write!(f, "localdatetime({})", quoted(value)),
            Self::Time(value) => write!(f, "time({})", quoted(value)),
            Self::LocalTime(value) => write!(f, "localtime({})", quoted(value)),
            Self::Duration(value) => write!(f, "duration({})", quoted(value)),
            Self::Point2D { srid, x, y } => {
                if *srid == 4326 {
                    write!(f, "point({{longitude: {x}, latitude: {y}}})")
                } else {
                    write!(f, "point({{x: {x}, y: {y}}})")
                }
            }
            Self::Point3D { srid, x, y, z } => {
                if *srid == 4979 {
                    write!(f, "point({{longitude: {x}, latitude: {y}, height: {z}}})")
                } else {
                    write!(f, "point({{x: {x}, y: {y}, z: {z}}})")
                }
            }
        }
    }
}

fn parse_two_digits(bytes: &[u8], index: usize) -> Option<u32> {
    let high = *bytes.get(index)?;
    let low = *bytes.get(index + 1)?;
    if !high.is_ascii_digit() || !low.is_ascii_digit() {
        return None;
    }
    Some(u32::from(high - b'0') * 10 + u32::from(low - b'0'))
}

fn parse_four_digits(bytes: &[u8], index: usize) -> Option<u32> {
    let mut value = 0u32;
    for offset in 0..4 {
        let digit = *bytes.get(index + offset)?;
        if !digit.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u32::from(digit - b'0');
    }
    Some(value)
}

fn is_leap_year(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

fn days_in_month(year: u32, month: u32) -> Option<u32> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 if is_leap_year(year) => Some(29),
        2 => Some(28),
        _ => None,
    }
}

/// Parses `YYYY-MM-DD` and checks that the calendar date exists.
fn parse_date(value: &str) -> Option<(u32, u32, u32)> {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = parse_four_digits(bytes, 0)?;
    let month = parse_two_digits(bytes, 5)?;
    let day = parse_two_digits(bytes, 8)?;
    let max_day = days_in_month(year, month)?;
    if day == 0 || day > max_day {
        return None;
    }
    Some((year, month, day))
}

fn validate_iso_date(value: &str) -> std::result::Result<(), String> {
    parse_date(value)
        .map(|_| ())
        .ok_or_else(|| format!("Invalid date literal '{value}': expected ISO-8601 'YYYY-MM-DD'"))
}

fn split_time_offset(value: &str) -> Option<(&str, Option<&str>)> {
    if let Some(clock) = value.strip_suffix('Z') {
        return Some((clock, Some("Z")));
    }
    if let Some(index) = value.rfind(['+', '-']) {
        if index == 0 {
            return None;
        }
        return Some((&value[..index], Some(&value[index..])));
    }
    Some((value, None))
}

fn validate_clock(clock: &str) -> Option<()> {
    let bytes = clock.as_bytes();
    if bytes.len() < 8 || bytes[2] != b':' || bytes[5] != b':' {
        return None;
    }
    let hour = parse_two_digits(bytes, 0)?;
    let minute = parse_two_digits(bytes, 3)?;
    let second = parse_two_digits(bytes, 6)?;
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    if bytes.len() == 8 {
        return Some(());
    }
    if bytes[8] != b'.' {
        return None;
    }
    let fraction = &bytes[9..];
    if fraction.is_empty() || fraction.len() > 9 || !fraction.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(())
}

/// Parses an ISO-8601 UTC offset (`Z`, `+HH:MM` or `+HH:MM:SS`) into seconds.
///
/// Fractions of a minute are accepted because Python emits them for historical
/// local-mean-time zones; each emitter decides whether its engine can represent
/// the offset.
fn parse_offset_seconds(offset: &str) -> Option<i64> {
    if offset == "Z" {
        return Some(0);
    }
    let bytes = offset.as_bytes();
    if !matches!(bytes.len(), 6 | 9)
        || !matches!(bytes[0], b'+' | b'-')
        || bytes[3] != b':'
        || (bytes.len() == 9 && bytes[6] != b':')
    {
        return None;
    }
    let hour = i64::from(parse_two_digits(bytes, 1)?);
    let minute = i64::from(parse_two_digits(bytes, 4)?);
    let second = if bytes.len() == 9 {
        i64::from(parse_two_digits(bytes, 7)?)
    } else {
        0
    };
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let total = hour * 3_600 + minute * 60 + second;
    Some(if bytes[0] == b'-' { -total } else { total })
}

/// Returns the offset in seconds of a zoned ISO-8601 time string.
pub(crate) fn iso_time_offset_seconds(value: &str) -> Option<i64> {
    let (_, offset) = split_time_offset(value)?;
    parse_offset_seconds(offset?)
}

fn validate_offset(offset: &str) -> Option<()> {
    parse_offset_seconds(offset).map(|_| ())
}

fn validate_time_with_zone(value: &str, zoned: bool) -> Option<()> {
    let (clock, offset) = split_time_offset(value)?;
    validate_clock(clock)?;
    match (zoned, offset) {
        (true, Some(offset)) => validate_offset(offset),
        (false, None) => Some(()),
        _ => None,
    }
}

fn validate_iso_time(value: &str, zoned: bool) -> std::result::Result<(), String> {
    validate_time_with_zone(value, zoned).ok_or_else(|| {
        let expected = if zoned {
            "HH:MM:SS[.fff](Z|+HH:MM|-HH:MM)"
        } else {
            "HH:MM:SS[.fff]"
        };
        format!("Invalid time literal '{value}': expected ISO-8601 '{expected}'")
    })
}

fn validate_iso_datetime(value: &str, zoned: bool) -> std::result::Result<(), String> {
    let parsed = value.split_once('T').and_then(|(date, time)| {
        parse_date(date)?;
        validate_time_with_zone(time, zoned)
    });
    parsed.map(|_| ()).ok_or_else(|| {
        let expected = if zoned {
            "YYYY-MM-DDTHH:MM:SS[.fff](Z|+HH:MM|-HH:MM)"
        } else {
            "YYYY-MM-DDTHH:MM:SS[.fff]"
        };
        format!("Invalid date-time literal '{value}': expected ISO-8601 '{expected}'")
    })
}

fn add_days(mut year: u32, mut month: u32, mut day: u32, delta: i64) -> Option<(u32, u32, u32)> {
    let mut remaining = delta;
    while remaining > 0 {
        let last = days_in_month(year, month)?;
        if day < last {
            day += 1;
        } else {
            day = 1;
            if month == 12 {
                month = 1;
                year = year.checked_add(1)?;
            } else {
                month += 1;
            }
        }
        remaining -= 1;
    }
    while remaining < 0 {
        if day > 1 {
            day -= 1;
        } else {
            if month == 1 {
                month = 12;
                year = year.checked_sub(1)?;
            } else {
                month -= 1;
            }
            day = days_in_month(year, month)?;
        }
        remaining += 1;
    }
    Some((year, month, day))
}

/// Rewrites a zoned ISO-8601 date-time to the same instant in UTC.
///
/// Used by engines whose zoned date-time type cannot represent an offset with a
/// seconds component or beyond its accepted range.
pub(crate) fn normalise_iso_datetime_to_utc(value: &str) -> Option<String> {
    let (date, time) = value.split_once('T')?;
    let (year, month, day) = parse_date(date)?;
    let (clock, offset) = split_time_offset(time)?;
    validate_clock(clock)?;
    let offset_seconds = parse_offset_seconds(offset?)?;
    let bytes = clock.as_bytes();
    let hour = i64::from(parse_two_digits(bytes, 0)?);
    let minute = i64::from(parse_two_digits(bytes, 3)?);
    let second = i64::from(parse_two_digits(bytes, 6)?);
    let fraction = if bytes.len() > 8 { &clock[8..] } else { "" };
    let total_seconds = hour * 3_600 + minute * 60 + second - offset_seconds;
    let day_delta = total_seconds.div_euclid(86_400);
    let clock_seconds = total_seconds.rem_euclid(86_400);
    let (year, month, day) = add_days(year, month, day, day_delta)?;
    let hour = clock_seconds / 3_600;
    let minute = (clock_seconds % 3_600) / 60;
    let second = clock_seconds % 60;
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}{fraction}Z"
    ))
}

/// One parsed ISO-8601 duration component: its numeric text, designator and
/// whether it appeared in the time part after `T`.
pub(crate) struct DurationPart {
    pub(crate) value: String,
    pub(crate) designator: char,
    pub(crate) is_time: bool,
    /// Effective sign after combining the leading sign with a per-component sign.
    pub(crate) negative: bool,
}

/// Parses an ISO-8601 duration into its ordered components.
///
/// The returned parts preserve the caller's numeric text (including a
/// fractional part) so a dialect that cannot parse ISO-8601 directly can be
/// given an equivalent SQL interval string without losing precision.
pub(crate) fn parse_iso_duration(value: &str) -> Option<(bool, Vec<DurationPart>)> {
    let mut chars = value.chars().peekable();
    let negative = match chars.peek() {
        Some('+') => {
            chars.next();
            false
        }
        Some('-') => {
            chars.next();
            true
        }
        _ => false,
    };
    if chars.next()? != 'P' {
        return None;
    }
    let mut parts = Vec::new();
    let mut in_time = false;
    let mut last_date_rank = 0u8;
    let mut last_time_rank = 0u8;
    let mut saw_designator = false;
    let mut saw_time_designator = false;
    while let Some(&ch) = chars.peek() {
        if ch == 'T' {
            if in_time {
                return None;
            }
            chars.next();
            in_time = true;
            continue;
        }
        let component_negative = match chars.peek() {
            Some('+') => {
                chars.next();
                Some(false)
            }
            Some('-') => {
                chars.next();
                Some(true)
            }
            _ => None,
        };
        let mut number = String::new();
        let mut saw_dot = false;
        while let Some(&ch) = chars.peek() {
            if ch.is_ascii_digit() {
                number.push(ch);
                chars.next();
            } else if ch == '.' && !saw_dot && !number.is_empty() {
                saw_dot = true;
                number.push(ch);
                chars.next();
            } else {
                break;
            }
        }
        if number.is_empty() || number == "." {
            return None;
        }
        let designator = chars.next()?;
        let rank = match designator {
            'Y' if !in_time => 1,
            'M' if !in_time => 2,
            'W' if !in_time => 3,
            'D' if !in_time => 4,
            'H' if in_time => 1,
            'M' if in_time => 2,
            'S' if in_time => 3,
            _ => return None,
        };
        if in_time {
            if rank <= last_time_rank {
                return None;
            }
            last_time_rank = rank;
        } else {
            if rank <= last_date_rank {
                return None;
            }
            last_date_rank = rank;
        }
        saw_designator = true;
        saw_time_designator |= in_time;
        parts.push(DurationPart {
            value: number,
            designator,
            is_time: in_time,
            negative: component_negative.unwrap_or(negative),
        });
    }
    if !saw_designator || (in_time && !saw_time_designator) {
        return None;
    }
    Some((negative, parts))
}

/// Rewrites an ISO-8601 duration into the SQL interval text PostgreSQL and
/// DuckDB accept, keeping a sign on every component.
pub(crate) fn iso_duration_to_sql_interval(value: &str) -> Option<String> {
    let (_, parts) = parse_iso_duration(value)?;
    let mut rendered = Vec::with_capacity(parts.len());
    for part in parts {
        let unit = match (part.designator, part.is_time) {
            ('Y', false) => "years",
            ('M', false) => "months",
            ('W', false) => "weeks",
            ('D', false) => "days",
            ('H', true) => "hours",
            ('M', true) => "minutes",
            ('S', true) => "seconds",
            _ => return None,
        };
        let sign = if part.negative { "-" } else { "" };
        rendered.push(format!("{sign}{} {unit}", part.value));
    }
    if rendered.is_empty() {
        return Some("0 seconds".to_string());
    }
    Some(rendered.join(" "))
}

/// Rewrites an ISO-8601 duration into the per-component sign spelling that
/// Memgraph and FalkorDB's `duration()` accept, for example `-P1DT2H` ->
/// `P-1DT-2H` or `-PT5M` -> `PT-5M`.
///
/// Only a Cypher-family `duration($p)` parameter uses this; the SQL interval
/// renderer already keeps a sign on every component, and FalkorDB/Apache AGE
/// bind the caller's original ISO text as a plain string.
pub(crate) fn iso_duration_to_per_component(value: &str) -> Option<String> {
    let (_, parts) = parse_iso_duration(value)?;
    let mut rendered = String::from("P");
    let mut in_time = false;
    let mut all_zero = true;
    for part in parts {
        if part.is_time && !in_time {
            rendered.push('T');
            in_time = true;
        }
        if part.negative {
            rendered.push('-');
        }
        rendered.push_str(&part.value);
        rendered.push(part.designator);
        all_zero &= part.value.chars().all(|ch| ch == '0' || ch == '.');
    }
    if all_zero {
        return Some("PT0S".to_string());
    }
    Some(rendered)
}

fn validate_point(srid: u32, x: f64, y: f64, z: Option<f64>) -> std::result::Result<(), String> {
    let dimensions_match = match z {
        None => matches!(srid, 4326 | 7203),
        Some(_) => matches!(srid, 4979 | 9157),
    };
    if !dimensions_match {
        return Err(format!(
            "Invalid point SRID {srid}: a {} point requires SRID {}",
            if z.is_some() { "3D" } else { "2D" },
            if z.is_some() {
                "4979 or 9157"
            } else {
                "4326 or 7203"
            }
        ));
    }
    if !x.is_finite() || !y.is_finite() || z.is_some_and(|value| !value.is_finite()) {
        return Err("Invalid point: coordinates must be finite numbers".to_string());
    }
    if matches!(srid, 4326 | 4979) {
        if !(-90.0..=90.0).contains(&y) {
            return Err(format!(
                "Invalid WGS-84 point: latitude {y} must be between -90 and 90 degrees"
            ));
        }
        if !(-180.0..=180.0).contains(&x) {
            return Err(format!(
                "Invalid WGS-84 point: longitude {x} must be between -180 and 180 degrees"
            ));
        }
    }
    Ok(())
}

/// A pagination value for `SKIP`/`OFFSET` and `LIMIT`: a literal row count or a
/// query parameter that is bound at execution time.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum PaginationValue {
    /// Literal non-negative row count.
    Count(u64),
    /// Query parameter name without the leading `$`.
    Parameter(String),
}

impl fmt::Display for PaginationValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Count(count) => write!(f, "{count}"),
            Self::Parameter(name) => write!(f, "${name}"),
        }
    }
}

/// Standard aggregation functions supported across graph query dialects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum AggregationFunc {
    /// Total count of elements: `COUNT(x)`
    Count,
    /// Distinct count of elements: `COUNT(DISTINCT x)`
    CountDistinct,
    /// Sum of numeric elements: `SUM(x)`
    Sum,
    /// Average of numeric elements: `AVG(x)`
    Avg,
    /// Minimum value: `MIN(x)`
    Min,
    /// Maximum value: `MAX(x)`
    Max,
    /// Collect elements into a list: `COLLECT(x)`
    Collect,
    /// Collect distinct elements into a list: `COLLECT(DISTINCT x)`
    CollectDistinct,
}

impl fmt::Display for AggregationFunc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Count => write!(f, "count"),
            Self::CountDistinct => write!(f, "count_distinct"),
            Self::Sum => write!(f, "sum"),
            Self::Avg => write!(f, "avg"),
            Self::Min => write!(f, "min"),
            Self::Max => write!(f, "max"),
            Self::Collect => write!(f, "collect"),
            Self::CollectDistinct => write!(f, "collect_distinct"),
        }
    }
}

/// Execution mode for graph query statements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ExecutionMode {
    /// Standard query execution without plan inspection.
    #[default]
    Normal,
    /// Dry run plan explanation without query execution.
    Explain,
    /// Live query execution with runtime profiling metrics.
    Profile,
    /// Both plan explanation and runtime profiling metrics requested.
    ExplainAndProfile,
}

impl ExecutionMode {
    /// Combines the current mode with explain.
    #[inline]
    pub fn with_explain(self) -> Self {
        match self {
            Self::Normal => Self::Explain,
            Self::Explain => Self::Explain,
            Self::Profile | Self::ExplainAndProfile => Self::ExplainAndProfile,
        }
    }

    /// Combines the current mode with profile.
    #[inline]
    pub fn with_profile(self) -> Self {
        match self {
            Self::Normal => Self::Profile,
            Self::Profile => Self::Profile,
            Self::Explain | Self::ExplainAndProfile => Self::ExplainAndProfile,
        }
    }

    /// Returns the string representation.
    #[inline]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Explain => "explain",
            Self::Profile => "profile",
            Self::ExplainAndProfile => "explain_and_profile",
        }
    }
}

impl fmt::Display for ExecutionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Projection column item inside a RETURN or SELECT clause.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ProjectionItem {
    /// Target expression handle to project
    pub expression: NodeHandle,
    /// Optional output column alias (e.g. `AS alias_name`)
    pub alias: Option<String>,
    /// Optional aggregation function applied to the expression
    pub aggregation: Option<AggregationFunc>,
    /// Whether this item is the wildcard projection `*`
    ///
    /// A wildcard carries every variable in scope forward. It has no alias and
    /// no aggregation. The expression handle points at an `Identifier("*")`
    /// sentinel so handle-walking code stays panic-free; this flag is the
    /// authoritative meaning.
    #[cfg_attr(feature = "serde", serde(default))]
    pub is_wildcard: bool,
}

impl ProjectionItem {
    /// Creates a direct projection item without alias or aggregation.
    pub const fn simple(expression: NodeHandle) -> Self {
        Self {
            expression,
            alias: None,
            aggregation: None,
            is_wildcard: false,
        }
    }

    /// Creates the wildcard projection item `*`.
    pub fn wildcard(arena: &mut QueryAstArena) -> Self {
        let expression = arena.alloc(AstNode::Identifier("*".to_string()));
        Self {
            expression,
            alias: None,
            aggregation: None,
            is_wildcard: true,
        }
    }

    /// Creates an aliased projection item.
    pub fn aliased(expression: NodeHandle, alias: impl Into<String>) -> Self {
        Self {
            expression,
            alias: Some(alias.into()),
            aggregation: None,
            is_wildcard: false,
        }
    }

    /// Creates an aggregated projection item with alias.
    pub fn aggregate(
        expression: NodeHandle,
        func: AggregationFunc,
        alias: Option<impl Into<String>>,
    ) -> Self {
        Self {
            expression,
            alias: alias.map(Into::into),
            aggregation: Some(func),
            is_wildcard: false,
        }
    }
}

/// One selector inside a map projection (`target { .prop, .*, key: expr }`).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum MapProjectionElement {
    /// Property selector: `.name`
    Property(String),
    /// Computed or renamed entry: `key: expr`
    Entry {
        /// Output key of the entry
        key: String,
        /// Value expression handle
        expression: NodeHandle,
    },
    /// All-properties wildcard selector: `.*`
    AllProperties,
}

/// Typed label expression supporting boolean combinations and wildcards.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum LabelExpression {
    /// Single label name (e.g. `Person`)
    Label(String),
    /// Logical AND conjunction (e.g. `:Person & :Employee`)
    And(Box<LabelExpression>, Box<LabelExpression>),
    /// Logical OR disjunction (e.g. `:Teacher | :Student`)
    Or(Box<LabelExpression>, Box<LabelExpression>),
    /// Logical NOT negation (e.g. `!Bot`)
    Not(Box<LabelExpression>),
    /// Wildcard label matching any label (`%` or `*`)
    Wildcard,
}

impl LabelExpression {
    /// Checks if this label expression contains the specified label (case-insensitive or exact).
    pub fn contains_label(&self, target: &str) -> bool {
        match self {
            LabelExpression::Label(l) => l.eq_ignore_ascii_case(target),
            LabelExpression::And(a, b) | LabelExpression::Or(a, b) => {
                a.contains_label(target) || b.contains_label(target)
            }
            LabelExpression::Not(n) => n.contains_label(target),
            LabelExpression::Wildcard => false,
        }
    }
    /// Creates a single label expression.
    #[inline]
    pub fn label(name: impl Into<String>) -> Self {
        Self::Label(name.into())
    }

    /// Creates an AND conjunction of two label expressions.
    #[inline]
    pub fn and(left: Self, right: Self) -> Self {
        Self::And(Box::new(left), Box::new(right))
    }

    /// Creates an OR disjunction of two label expressions.
    #[inline]
    pub fn or(left: Self, right: Self) -> Self {
        Self::Or(Box::new(left), Box::new(right))
    }

    /// Creates a NOT negation of a label expression.
    #[inline]
    #[allow(clippy::should_implement_trait)]
    pub fn not(inner: Self) -> Self {
        Self::Not(Box::new(inner))
    }

    /// Creates a wildcard matching any label (`%` or `*`).
    #[inline]
    pub fn wildcard() -> Self {
        Self::Wildcard
    }

    /// Parses a string label expression into a typed [`LabelExpression`].
    pub fn parse(input: &str) -> std::result::Result<Self, String> {
        let tokens = tokenize_label_expr(input)?;
        if tokens.is_empty() {
            return Err("Empty label expression".to_string());
        }
        let mut pos = 0;
        let expr = parse_disjunction(&tokens, &mut pos)?;
        if pos < tokens.len() {
            return Err(format!(
                "Unexpected trailing tokens in label expression '{input}'"
            ));
        }
        Ok(expr)
    }

    /// Parses a label string with heuristic fallback.
    ///
    /// If parsing succeeds, returns the typed expression. If parsing encounters
    /// an error, gracefully falls back to a literal single label with the trimmed text.
    pub fn parse_heuristic(input: &str) -> Self {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Self::Wildcard;
        }
        Self::parse(trimmed).unwrap_or_else(|_| Self::Label(trimmed.to_string()))
    }

    /// Constructs a conjunction expression from an iterator of label strings.
    ///
    /// Empty iterators return `None`. Each string is parsed using [`Self::parse_heuristic`]
    /// and joined with `And` in a balanced tree, so a long list does not build
    /// a tree deep enough to overflow the stack during validation or emission.
    /// The compiled text is identical to the previous left-nested tree.
    pub fn from_labels<I, S>(labels: I) -> Option<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let expressions = labels
            .into_iter()
            .map(|label| Self::parse_heuristic(label.as_ref()))
            .collect();
        Self::and_all(expressions)
    }

    /// Constructs a disjunction expression from an iterator of relationship types.
    ///
    /// Empty iterators return `None`. In Cypher and ISO GQL, multiple relationship types
    /// (e.g. `[:KNOWS|FOLLOWS]`) indicate alternatives (`Or`). The tree is
    /// balanced for the same reason as [`Self::from_labels`].
    pub fn from_edge_types<I, S>(edge_types: I) -> Option<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let expressions = edge_types
            .into_iter()
            .map(|edge_type| Self::parse_heuristic(edge_type.as_ref()))
            .collect();
        Self::or_all(expressions)
    }

    /// Combines expressions with `And` in a balanced tree.
    pub(crate) fn and_all(expressions: Vec<Self>) -> Option<Self> {
        Self::fold_balanced(expressions, Self::and)
    }

    /// Combines expressions with `Or` in a balanced tree.
    pub(crate) fn or_all(expressions: Vec<Self>) -> Option<Self> {
        Self::fold_balanced(expressions, Self::or)
    }

    fn fold_balanced(mut level: Vec<Self>, combine: impl Fn(Self, Self) -> Self) -> Option<Self> {
        if level.is_empty() {
            return None;
        }
        while level.len() > 1 {
            let mut next = Vec::with_capacity(level.len().div_ceil(2));
            let mut items = level.into_iter();
            while let Some(left) = items.next() {
                match items.next() {
                    Some(right) => next.push(combine(left, right)),
                    None => next.push(left),
                }
            }
            level = next;
        }
        level.pop()
    }

    /// Collects all concrete label names referenced within this expression in order of appearance.
    pub fn collect_labels(&self) -> Vec<String> {
        let mut result = Vec::new();
        self.collect_labels_into(&mut result);
        result
    }

    fn collect_labels_into(&self, acc: &mut Vec<String>) {
        match self {
            Self::Label(s) => {
                if !acc.contains(s) {
                    acc.push(s.clone());
                }
            }
            Self::And(l, r) | Self::Or(l, r) => {
                l.collect_labels_into(acc);
                r.collect_labels_into(acc);
            }
            Self::Not(inner) => {
                inner.collect_labels_into(acc);
            }
            Self::Wildcard => {}
        }
    }

    /// Returns `true` if this expression is a pure conjunction of one or more simple labels.
    pub fn is_simple_conjunction(&self) -> bool {
        match self {
            Self::Label(_) => true,
            Self::And(l, r) => l.is_simple_conjunction() && r.is_simple_conjunction(),
            _ => false,
        }
    }

    /// Returns `true` if this expression is a pure disjunction of one or more simple labels.
    pub fn is_simple_disjunction(&self) -> bool {
        match self {
            Self::Label(_) => true,
            Self::Or(l, r) => l.is_simple_disjunction() && r.is_simple_disjunction(),
            _ => false,
        }
    }

    /// If this expression is a simple conjunction, returns the flat list of label names.
    pub fn to_conjunction_labels(&self) -> Option<Vec<String>> {
        if self.is_simple_conjunction() {
            let mut labels = Vec::new();
            self.collect_conjunction_labels(&mut labels);
            Some(labels)
        } else {
            None
        }
    }

    fn collect_conjunction_labels(&self, acc: &mut Vec<String>) {
        match self {
            Self::Label(s) => acc.push(s.clone()),
            Self::And(l, r) => {
                l.collect_conjunction_labels(acc);
                r.collect_conjunction_labels(acc);
            }
            _ => {}
        }
    }

    /// If this expression is a simple disjunction, returns the flat list of label names.
    pub fn to_disjunction_labels(&self) -> Option<Vec<String>> {
        if self.is_simple_disjunction() {
            let mut labels = Vec::new();
            self.collect_disjunction_labels(&mut labels);
            Some(labels)
        } else {
            None
        }
    }

    fn collect_disjunction_labels(&self, acc: &mut Vec<String>) {
        match self {
            Self::Label(s) => acc.push(s.clone()),
            Self::Or(l, r) => {
                l.collect_disjunction_labels(acc);
                r.collect_disjunction_labels(acc);
            }
            _ => {}
        }
    }
}

impl fmt::Display for LabelExpression {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Label(s) => write!(f, "{s}"),
            Self::Wildcard => write!(f, "%"),
            Self::Not(inner) => match &**inner {
                Self::And(_, _) | Self::Or(_, _) => write!(f, "!({inner})"),
                _ => write!(f, "!{inner}"),
            },
            Self::And(left, right) => {
                let left_str = match &**left {
                    Self::Or(_, _) => format!("({left})"),
                    _ => format!("{left}"),
                };
                let right_str = match &**right {
                    Self::Or(_, _) => format!("({right})"),
                    _ => format!("{right}"),
                };
                write!(f, "{left_str} & {right_str}")
            }
            Self::Or(left, right) => {
                write!(f, "{left} | {right}")
            }
        }
    }
}

impl std::ops::Not for LabelExpression {
    type Output = Self;

    #[inline]
    fn not(self) -> Self::Output {
        Self::Not(Box::new(self))
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
enum LabelToken {
    Ident(String),
    And,
    Or,
    Not,
    Wildcard,
    LParen,
    RParen,
}

fn tokenize_label_expr(input: &str) -> std::result::Result<Vec<LabelToken>, String> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();

    while let Some(&ch) = chars.peek() {
        match ch {
            ' ' | '\t' | '\r' | '\n' | ':' => {
                chars.next();
            }
            '&' => {
                chars.next();
                tokens.push(LabelToken::And);
            }
            '|' => {
                chars.next();
                tokens.push(LabelToken::Or);
            }
            '!' => {
                chars.next();
                tokens.push(LabelToken::Not);
            }
            '%' | '*' => {
                chars.next();
                tokens.push(LabelToken::Wildcard);
            }
            '(' => {
                chars.next();
                tokens.push(LabelToken::LParen);
            }
            ')' => {
                chars.next();
                tokens.push(LabelToken::RParen);
            }
            '`' => {
                chars.next();
                let mut name = String::new();
                for c in chars.by_ref() {
                    if c == '`' {
                        break;
                    }
                    name.push(c);
                }
                tokens.push(LabelToken::Ident(name));
            }
            _ if ch.is_alphanumeric() || ch == '_' || ch == '-' => {
                let mut ident = String::new();
                while let Some(&c) = chars.peek() {
                    if c.is_alphanumeric() || c == '_' || c == '-' {
                        ident.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                match ident.to_ascii_uppercase().as_str() {
                    "AND" => tokens.push(LabelToken::And),
                    "OR" => tokens.push(LabelToken::Or),
                    "NOT" => tokens.push(LabelToken::Not),
                    _ => tokens.push(LabelToken::Ident(ident)),
                }
            }
            _ => {
                return Err(format!("Unexpected character '{ch}' in label expression"));
            }
        }
    }

    Ok(tokens)
}

fn parse_disjunction(
    tokens: &[LabelToken],
    pos: &mut usize,
) -> std::result::Result<LabelExpression, String> {
    let mut left = parse_conjunction(tokens, pos)?;
    while *pos < tokens.len() && tokens[*pos] == LabelToken::Or {
        *pos += 1;
        let right = parse_conjunction(tokens, pos)?;
        left = LabelExpression::or(left, right);
    }
    Ok(left)
}

fn parse_conjunction(
    tokens: &[LabelToken],
    pos: &mut usize,
) -> std::result::Result<LabelExpression, String> {
    let mut left = parse_unary(tokens, pos)?;
    while *pos < tokens.len() && tokens[*pos] == LabelToken::And {
        *pos += 1;
        let right = parse_unary(tokens, pos)?;
        left = LabelExpression::and(left, right);
    }
    Ok(left)
}

fn parse_unary(
    tokens: &[LabelToken],
    pos: &mut usize,
) -> std::result::Result<LabelExpression, String> {
    if *pos < tokens.len() && tokens[*pos] == LabelToken::Not {
        *pos += 1;
        let inner = parse_unary(tokens, pos)?;
        return Ok(LabelExpression::not(inner));
    }
    parse_primary(tokens, pos)
}

fn parse_primary(
    tokens: &[LabelToken],
    pos: &mut usize,
) -> std::result::Result<LabelExpression, String> {
    if *pos >= tokens.len() {
        return Err("Unexpected end of label expression".to_string());
    }

    match &tokens[*pos] {
        LabelToken::Ident(name) => {
            let expr = LabelExpression::label(name.clone());
            *pos += 1;
            Ok(expr)
        }
        LabelToken::Wildcard => {
            *pos += 1;
            Ok(LabelExpression::wildcard())
        }
        LabelToken::LParen => {
            *pos += 1;
            let expr = parse_disjunction(tokens, pos)?;
            if *pos >= tokens.len() || tokens[*pos] != LabelToken::RParen {
                return Err("Unclosed parenthesis in label expression".to_string());
            }
            *pos += 1;
            Ok(expr)
        }
        other => Err(format!("Unexpected token {other:?} in label expression")),
    }
}

/// One ordered clause in a [`AstNode::QueryStatement`] pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum QueryClause {
    /// `LOAD CSV` clause handle.
    LoadCsv(NodeHandle),
    /// `UNWIND` clause handle.
    Unwind(NodeHandle),
    /// `MATCH` / `OPTIONAL MATCH` clause handle.
    Match(NodeHandle),
    /// Linear `LET` / `FILTER` statement handle.
    Linear(NodeHandle),
    /// Intermediate `WITH` projection handle.
    With(NodeHandle),
    /// Mutation clause handle (`CREATE`, `MERGE`, `SET`, `DELETE`, `REMOVE`).
    Mutation(NodeHandle),
    /// Procedure call handle (`CALL <proc>(args) YIELD ...`) inside a pipeline.
    ProcedureCall(NodeHandle),
    /// Anonymous subquery call handle (`CALL [(imports)] { ... } [IN TRANSACTIONS ...]`)
    /// inside a pipeline.
    CallSubquery(NodeHandle),
    /// Final `RETURN` projection handle.
    Return(NodeHandle),
}

impl QueryClause {
    /// Returns the AST handle backing this pipeline clause.
    #[inline(always)]
    pub fn handle(self) -> NodeHandle {
        match self {
            Self::LoadCsv(handle)
            | Self::Unwind(handle)
            | Self::Match(handle)
            | Self::Linear(handle)
            | Self::With(handle)
            | Self::Mutation(handle)
            | Self::ProcedureCall(handle)
            | Self::CallSubquery(handle)
            | Self::Return(handle) => handle,
        }
    }
}

/// The core Abstract Syntax Tree (AST) node enum.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum AstNode {
    /// Graph Node pattern: `(variable:Label1:Label2 { predicates })`
    NodePattern {
        /// Optional node variable / binding alias (e.g. `p` in `(p:Person)`)
        variable: Option<String>,
        /// Typed label expression associated with the vertex (e.g. `Person & Developer`)
        label_expression: Option<LabelExpression>,
        /// Inlined or attached predicate handles
        predicates: Vec<NodeHandle>,
    },
    /// Relationship pattern: `-[variable:TYPE1|TYPE2*min..max]->`
    EdgePattern {
        /// Optional edge variable alias (e.g. `r` in `-[r:KNOWS]->`)
        variable: Option<String>,
        /// Typed relationship label expression (e.g. `KNOWS | FOLLOWS`)
        label_expression: Option<LabelExpression>,
        /// Edge traversal direction
        direction: Direction,
        /// Minimum path hops for variable-length traversals (e.g. `1` in `*1..3`)
        min_hops: Option<u32>,
        /// Maximum path hops for variable-length traversals (e.g. `3` in `*1..3`)
        max_hops: Option<u32>,
        /// Inlined predicates on relationship properties
        predicates: Vec<NodeHandle>,
        /// Destination target node handle
        target_node: NodeHandle,
    },
    /// Connected path sequence starting at a node followed by 1..N edge patterns.
    PathChain {
        /// Optional path variable alias (e.g. `p` in `p = ...`)
        path_variable: Option<String>,
        /// Path traversal search mode (WALK, TRAIL, SIMPLE, ACYCLIC)
        path_mode: PathMode,
        /// Starting node handle
        start_node: NodeHandle,
        /// Sequence of connected edge pattern handles
        edges: Vec<NodeHandle>,
    },
    /// Binary expression (e.g. `left = right`, `age > 21`, `a + b`, `a AND b`).
    BinaryExpression {
        /// Left-hand operand handle
        left: NodeHandle,
        /// Operator
        op: BinaryOp,
        /// Right-hand operand handle
        right: NodeHandle,
    },
    /// Unary expression (e.g. `NOT p.active`, `-p.score`, `p.name IS NOT NULL`).
    UnaryExpression {
        /// Operator
        op: UnaryOp,
        /// Operand handle
        operand: NodeHandle,
    },
    /// Scalar, string, or temporal function call (e.g. `toLower(p.name)`, `coalesce(a, b)`, `datetime()`).
    FunctionCall {
        /// Function name (e.g. "toLower", "toUpper", "trim", "split", "coalesce", "size", "head", "tail", "datetime", "date.truncate", "duration")
        name: String,
        /// Arguments expression handles
        arguments: Vec<NodeHandle>,
    },
    /// Conditional CASE expression: `CASE [operand] WHEN w1 THEN t1 ... [ELSE e] END`.
    CaseExpression {
        /// Optional operand for simple case: `CASE p.status WHEN 'A' THEN 1 ...`
        operand: Option<NodeHandle>,
        /// List of `(WHEN condition, THEN result)` branches
        when_then_branches: Vec<(NodeHandle, NodeHandle)>,
        /// Optional `ELSE default_expr` branch
        else_branch: Option<NodeHandle>,
    },
    /// List comprehension: `[x IN list WHERE x > 5 | x * 2]`.
    ListComprehension {
        /// Iteration variable name (e.g. "x")
        variable: String,
        /// Source list expression handle
        list_expression: NodeHandle,
        /// Optional WHERE filter predicate handle
        where_filter: Option<NodeHandle>,
        /// Optional mapping/projection expression handle
        map_expression: Option<NodeHandle>,
    },
    /// Pattern comprehension: `[(u)-[:FRIENDS_WITH]->(f) WHERE f.age > 20 | f.name]`.
    PatternComprehension {
        /// Path pattern handle (NodePattern or PathChain)
        path: NodeHandle,
        /// Optional WHERE filter predicate handle
        where_filter: Option<NodeHandle>,
        /// Projection expression handle
        projection: NodeHandle,
    },
    /// Existential subquery block: `EXISTS { MATCH (u)-[:POSTED]->(p) WHERE p.views > 100 }`.
    ExistsSubquery {
        /// Target subquery handle (PathChain, MatchClause, or QueryStatement)
        subquery: NodeHandle,
    },
    /// Scalar subquery count block: `COUNT { (u)-[:FOLLOWS]->() }`.
    CountSubquery {
        /// Target subquery handle (PathChain, MatchClause, or QueryStatement)
        subquery: NodeHandle,
    },
    /// Scalar list-collecting subquery expression:
    /// `COLLECT { MATCH ... RETURN expr ORDER BY ... LIMIT ... }`.
    CollectSubquery {
        /// Handle to a `QueryStatement` or `UnionStatement` returning exactly
        /// one column and containing no mutations.
        subquery: NodeHandle,
    },
    /// Anonymous `CALL` subquery clause:
    /// `CALL [(imports)] { ... } [IN TRANSACTIONS [OF n ROWS]]`.
    CallSubquery {
        /// Handle to a `QueryStatement` or `UnionStatement`.
        subquery: NodeHandle,
        /// Outer variables explicitly imported into the subquery scope.
        import_variables: Vec<String>,
        /// Whether the subquery runs in batched sub-transactions.
        in_transactions: bool,
        /// Optional batch size (`OF n ROWS`); only valid with `in_transactions`.
        ///
        /// A value above [`i64::MAX`] is rejected by the emitters and the Query
        /// Spec exporter with a coded error, so a hand-built node can never emit
        /// or export a negative batch size.
        batch_size: Option<u64>,
    },
    /// Explicit list literal of expressions: `[expr1, expr2, ...]`.
    ListLiteral(Vec<NodeHandle>),
    /// Map literal of expression values: `{key1: expr1, key2: expr2}`.
    ///
    /// Every key must satisfy the same identifier rule as a property name, so a
    /// key can never carry statement or map syntax.
    MapLiteral(Vec<(String, NodeHandle)>),
    /// Map projection over a bound variable: `target {.prop, .*, key: expr}`.
    MapProjection {
        /// Bound variable handle; a map projection target must be an identifier
        target: NodeHandle,
        /// Selectors and computed entries; always non-empty after validation
        elements: Vec<MapProjectionElement>,
    },
    /// Property access: `target.property_name` (e.g. `p.age`).
    PropertyAccess {
        /// Variable / Target handle
        target: NodeHandle,
        /// Property name string
        property: String,
    },
    /// Label predicate on a bound node or relationship: `i:TextNode` or `i:A:B`.
    ///
    /// Every listed label must be present, matching the conjunction meaning of
    /// the Cypher form `i:A:B`.
    LabelPredicate {
        /// Bound variable name (for example `i`).
        variable: String,
        /// Labels that must all be present; always non-empty.
        labels: Vec<String>,
    },
    /// Literal constant value or query parameter.
    Literal(LiteralValue),
    /// Named identifier reference (e.g. `p`, `director_name`).
    Identifier(String),
    /// Explicit named query parameter reference: `$batch`, `$user_id`.
    Parameter(String),
    /// UNWIND clause for batch unrolling: `UNWIND $batch AS row`.
    UnwindClause {
        /// Expression handle representing the batch list (Parameter / Literal / Identifier)
        expression: NodeHandle,
        /// Alias identifier name for each unrolled row (e.g. "row")
        alias: String,
    },
    /// Dedicated WHERE clause block.
    WhereClause {
        /// Root predicate expression handle
        root_predicate: NodeHandle,
    },
    /// MATCH pattern clause block.
    MatchClause {
        /// Whether this is an `OPTIONAL MATCH`
        optional: bool,
        /// Path pattern handles in this match clause
        paths: Vec<NodeHandle>,
        /// Optional WHERE filter attached directly to this match block
        where_clause: Option<NodeHandle>,
    },
    /// RETURN / COLUMNS projection clause.
    ReturnClause {
        /// Whether to return distinct results (`RETURN DISTINCT`)
        distinct: bool,
        /// Projected column items
        projections: Vec<ProjectionItem>,
        /// Order by clauses: `(expression_handle, is_ascending)`
        order_by: Vec<(NodeHandle, bool)>,
        /// Skip / Offset count or parameter
        skip: Option<PaginationValue>,
        /// Limit count or parameter
        limit: Option<PaginationValue>,
    },
    /// Database procedure / function call (e.g. `CALL apoc.path.subgraphNodes(...) YIELD node`).
    ProcedureCall {
        /// Execution mode (Normal, Explain, Profile, ExplainAndProfile)
        execution_mode: ExecutionMode,
        /// Procedure namespace (e.g. `Some("apoc.path")`)
        namespace: Option<String>,
        /// Procedure name (e.g. `"subgraphNodes"`)
        procedure: String,
        /// Arguments expression handles
        arguments: Vec<NodeHandle>,
        /// Output yield items
        yield_items: Vec<String>,
    },
    /// CREATE mutation clause creating nodes or relationship paths: `CREATE (p:Person {name: 'Alice'})`.
    CreateClause {
        /// Patterns to create (NodePattern or PathChain handles)
        paths: Vec<NodeHandle>,
    },
    /// MERGE idempotent upsert clause: `MERGE (p:Person {id: $__v0}) ON CREATE SET ... ON MATCH SET ...`.
    MergeClause {
        /// Target pattern to match or create (NodePattern or PathChain handle)
        path: NodeHandle,
        /// Optional ON CREATE SET mutation handles
        on_create_set: Vec<NodeHandle>,
        /// Optional ON MATCH SET mutation handles
        on_match_set: Vec<NodeHandle>,
    },
    /// SET property mutation clause: `SET p.age = $__v0, p += $props`.
    SetClause {
        /// Mutation assignment expression handles (SetItem handles)
        items: Vec<NodeHandle>,
    },
    /// Property assignment or map merge item in a SET clause.
    SetItem {
        /// Target PropertyAccess or Variable handle
        target: NodeHandle,
        /// Assigned value or map expression handle
        value: NodeHandle,
        /// Whether this is a map merge assignment (`+=`)
        is_merge: bool,
    },
    /// Label addition in a SET clause: `SET n:Label1:Label2`.
    ///
    /// Emitted as a SET item so `MERGE ... ON CREATE SET n:Extra` can add labels
    /// only when the node is created.
    SetLabels {
        /// Bound node variable receiving the labels.
        variable: String,
        /// Labels to add; always non-empty.
        labels: Vec<String>,
    },
    /// DELETE node or relationship entity clause: `DELETE p` or `DETACH DELETE p`.
    DeleteClause {
        /// Whether to detach connecting relationships before deleting (`DETACH DELETE`)
        detach: bool,
        /// Variable / Identifier handles of entities to delete
        targets: Vec<NodeHandle>,
    },
    /// REMOVE property or label clause: `REMOVE p.age` or `REMOVE p:Inactive`.
    RemoveClause {
        /// Target handles to remove (PropertyAccess or Variable/Label handles)
        items: Vec<NodeHandle>,
    },
    /// LOAD CSV file ingestion clause: `LOAD CSV WITH HEADERS FROM 'file:///...' AS row`.
    LoadCsvClause {
        /// URL literal or parameter expression handle
        url: NodeHandle,
        /// Whether headers are present: `WITH HEADERS`
        with_headers: bool,
        /// Row variable alias (e.g. `row`)
        alias: String,
    },
    /// WITH intermediate pipeline projection clause: `WITH p, count(m) AS cnt WHERE cnt > 5`.
    WithClause {
        /// Whether distinct: `WITH DISTINCT ...`
        distinct: bool,
        /// Projected column items
        projections: Vec<ProjectionItem>,
        /// Order by clauses: `(expression_handle, is_ascending)`
        order_by: Vec<(NodeHandle, bool)>,
        /// Skip / Offset count or parameter
        skip: Option<PaginationValue>,
        /// Limit count or parameter
        limit: Option<PaginationValue>,
        /// Optional WHERE filter attached directly to this WITH clause
        where_clause: Option<NodeHandle>,
    },
    /// LET linear computed variable assignment statement: `LET var = expression`.
    LetClause {
        /// Target computed variable alias name
        variable: String,
        /// Expression handle
        expression: NodeHandle,
    },
    /// FILTER standalone linear record filter statement: `FILTER predicate`.
    FilterClause {
        /// Filter predicate expression handle
        predicate: NodeHandle,
    },
    /// Complete graph query statement with clauses in emission order.
    QueryStatement {
        /// Execution mode (Normal, Explain, Profile, ExplainAndProfile)
        execution_mode: ExecutionMode,
        /// Ordered clause pipeline (LOAD CSV, UNWIND, MATCH, linear statements,
        /// WITH, mutations, and RETURN).
        clauses: Vec<QueryClause>,
    },
    /// Set combination of two or more query branches: `q1 UNION [ALL] q2 ...`.
    UnionStatement {
        /// Execution mode (Normal, Explain, Profile, ExplainAndProfile)
        execution_mode: ExecutionMode,
        /// Two or more branch handles (`QueryStatement` or nested `UnionStatement`).
        queries: Vec<NodeHandle>,
        /// `true` for `UNION ALL`, `false` for `UNION` (distinct).
        all: bool,
        /// Optional whole-union `ORDER BY` entries: `(expression_handle, is_ascending)`.
        order_by: Vec<(NodeHandle, bool)>,
        /// Optional whole-union `SKIP` / `OFFSET`.
        skip: Option<PaginationValue>,
        /// Optional whole-union `LIMIT`.
        limit: Option<PaginationValue>,
    },
}

impl AstNode {
    /// Returns the ordered clause pipeline when this node is a `QueryStatement`.
    #[inline(always)]
    pub fn query_clauses(&self) -> Option<&[QueryClause]> {
        match self {
            Self::QueryStatement { clauses, .. } => Some(clauses),
            _ => None,
        }
    }

    /// Returns the handle of the first `LOAD CSV` clause in this statement's
    /// pipeline, or `None` when the pipeline has no `LOAD CSV` clause.
    ///
    /// A validated [`AstNode::QueryStatement`] has at most one `LOAD CSV`, so
    /// "first" is also "the only" one; scope validation rejects a second.
    pub fn query_load_csv(&self) -> Option<NodeHandle> {
        self.query_clauses()?
            .iter()
            .find_map(|clause| match clause {
                QueryClause::LoadCsv(handle) => Some(*handle),
                _ => None,
            })
    }

    /// Iterates over the handles of pipeline clauses accepted by `predicate`,
    /// in pipeline order, without allocating.
    ///
    /// Returns an empty iterator when this node is not a `QueryStatement`.
    pub fn query_clause_handles<'a>(
        &'a self,
        predicate: impl Fn(&QueryClause) -> bool + 'a,
    ) -> impl Iterator<Item = NodeHandle> + 'a {
        self.query_clauses()
            .into_iter()
            .flatten()
            .filter(move |clause| predicate(clause))
            .map(|clause| clause.handle())
    }

    /// Iterates over all `UNWIND` handles in pipeline order.
    pub fn query_unwinds(&self) -> impl Iterator<Item = NodeHandle> + '_ {
        self.query_clause_handles(|clause| matches!(clause, QueryClause::Unwind(_)))
    }

    /// Iterates over all `MATCH` handles in pipeline order.
    pub fn query_matches(&self) -> impl Iterator<Item = NodeHandle> + '_ {
        self.query_clause_handles(|clause| matches!(clause, QueryClause::Match(_)))
    }

    /// Iterates over all linear `LET` / `FILTER` handles in pipeline order.
    pub fn query_linear_clauses(&self) -> impl Iterator<Item = NodeHandle> + '_ {
        self.query_clause_handles(|clause| matches!(clause, QueryClause::Linear(_)))
    }

    /// Iterates over all `WITH` handles in pipeline order.
    pub fn query_with_clauses(&self) -> impl Iterator<Item = NodeHandle> + '_ {
        self.query_clause_handles(|clause| matches!(clause, QueryClause::With(_)))
    }

    /// Iterates over all mutation handles in pipeline order.
    pub fn query_mutations(&self) -> impl Iterator<Item = NodeHandle> + '_ {
        self.query_clause_handles(|clause| matches!(clause, QueryClause::Mutation(_)))
    }

    /// Iterates over all procedure call handles in pipeline order.
    pub fn query_procedure_calls(&self) -> impl Iterator<Item = NodeHandle> + '_ {
        self.query_clause_handles(|clause| matches!(clause, QueryClause::ProcedureCall(_)))
    }

    /// Iterates over all anonymous `CALL` subquery handles in pipeline order.
    pub fn query_call_subqueries(&self) -> impl Iterator<Item = NodeHandle> + '_ {
        self.query_clause_handles(|clause| matches!(clause, QueryClause::CallSubquery(_)))
    }

    /// Returns the handle of the first `RETURN` clause in this statement's
    /// pipeline, or `None` when the pipeline has no `RETURN` clause.
    ///
    /// A validated [`AstNode::QueryStatement`] has at most one `RETURN`, so
    /// "first" is also "the only" one and it is the final clause; scope
    /// validation rejects a second.
    pub fn query_return_clause(&self) -> Option<NodeHandle> {
        self.query_clauses()?
            .iter()
            .find_map(|clause| match clause {
                QueryClause::Return(handle) => Some(*handle),
                _ => None,
            })
    }
}

impl AstNode {
    /// Returns the primary variable name if defined on this node or relationship pattern.
    pub fn variable(&self) -> Option<&str> {
        match self {
            Self::NodePattern { variable, .. } | Self::EdgePattern { variable, .. } => {
                variable.as_deref()
            }
            Self::Identifier(id) => Some(id.as_str()),
            _ => None,
        }
    }

    /// Returns the list of concrete labels referenced by this node pattern, or empty if none.
    pub fn node_labels(&self) -> Vec<String> {
        match self {
            Self::NodePattern {
                label_expression: Some(expr),
                ..
            } => expr.collect_labels(),
            _ => Vec::new(),
        }
    }

    /// Returns the list of relationship types referenced by this edge pattern, or empty if none.
    pub fn edge_types(&self) -> Vec<String> {
        match self {
            Self::EdgePattern {
                label_expression: Some(expr),
                ..
            } => expr.collect_labels(),
            _ => Vec::new(),
        }
    }

    /// Returns the canonical clause keyword if this AST node represents a mutation.
    pub fn mutation_clause_name(&self) -> Option<&'static str> {
        crate::governance::ast::node_mutation_clause_name(self)
    }

    /// Returns `true` if this AST node represents any graph mutation clause.
    pub fn is_mutation(&self) -> bool {
        self.mutation_clause_name().is_some()
    }

    /// Returns `true` if this AST node represents a destructive mutation (`DELETE`, `DETACH DELETE`, `REMOVE`).
    pub fn is_destructive_mutation(&self) -> bool {
        crate::governance::ast::node_is_destructive_mutation(self)
    }
}

/// Internal metadata tag attached by `selectin_relationship` to dialect-adaptive
/// element-identity and label projections stored in [`QueryAstArena`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub(crate) enum SelectInMetadataKind {
    ElementId,
    Labels,
}

/// Contiguous 32-bit memory arena allocator for AST nodes.
#[derive(Debug, Default, Clone)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct QueryAstArena {
    nodes: Vec<AstNode>,
    // Kept for the later edge-pushdown rule, which will reuse this marker for edge
    // patterns. The serialized key stays `pushed_node_predicates` so arenas written
    // before the field was generalised still deserialize.
    #[cfg_attr(feature = "serde", serde(default, rename = "pushed_node_predicates"))]
    pushed_pattern_predicates: std::collections::HashSet<(NodeHandle, NodeHandle)>,
    #[cfg_attr(feature = "serde", serde(default))]
    selectin_metadata: std::collections::HashMap<u32, SelectInMetadataKind>,
}

impl QueryAstArena {
    /// Creates a new empty memory arena with standard default capacity.
    #[inline(always)]
    pub fn new() -> Self {
        Self {
            nodes: Vec::with_capacity(32),
            pushed_pattern_predicates: std::collections::HashSet::new(),
            selectin_metadata: std::collections::HashMap::new(),
        }
    }

    /// Creates an arena with pre-allocated node capacity.
    #[inline(always)]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            nodes: Vec::with_capacity(capacity),
            pushed_pattern_predicates: std::collections::HashSet::new(),
            selectin_metadata: std::collections::HashMap::new(),
        }
    }

    /// Allocates an AST node into the arena and returns its 32-bit handle.
    #[inline(always)]
    pub fn alloc(&mut self, node: AstNode) -> NodeHandle {
        let index = self.nodes.len() as u32;
        self.nodes.push(node);
        NodeHandle(index)
    }

    /// Retrieves an immutable reference to an AST node by handle.
    #[inline(always)]
    pub fn get(&self, handle: NodeHandle) -> Result<&AstNode> {
        self.nodes
            .get(handle.0 as usize)
            .ok_or(Error::InvalidNodeHandle(handle.0))
    }

    /// Retrieves a mutable reference to an AST node by handle.
    #[inline(always)]
    pub fn get_mut(&mut self, handle: NodeHandle) -> Result<&mut AstNode> {
        self.nodes
            .get_mut(handle.0 as usize)
            .ok_or(Error::InvalidNodeHandle(handle.0))
    }

    /// Returns the number of allocated AST nodes in the arena.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Checks if the arena is empty.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Resets the arena memory for reuse across query compilations without reallocating.
    #[inline(always)]
    pub fn clear(&mut self) {
        self.nodes.clear();
        self.pushed_pattern_predicates.clear();
        self.selectin_metadata.clear();
    }

    /// Captures the current allocation checkpoint position of the arena.
    #[inline(always)]
    pub fn checkpoint(&self) -> usize {
        self.nodes.len()
    }

    /// Rolls back arena allocations to a prior checkpoint, discarding newly allocated nodes.
    #[inline(always)]
    pub fn rollback_to(&mut self, checkpoint: usize) {
        if checkpoint < self.nodes.len() {
            self.nodes.truncate(checkpoint);
            self.pushed_pattern_predicates
                .retain(|(node, pred)| node.index() < checkpoint && pred.index() < checkpoint);
            self.selectin_metadata
                .retain(|&idx, _| (idx as usize) < checkpoint);
        }
    }

    /// Records that `pred_handle` was moved onto a node or edge pattern by predicate
    /// pushdown.
    #[inline]
    pub(crate) fn mark_pushed_pattern_predicate(
        &mut self,
        pattern_handle: NodeHandle,
        pred_handle: NodeHandle,
    ) {
        self.pushed_pattern_predicates
            .insert((pattern_handle, pred_handle));
    }

    /// Returns `true` when `pred_handle` on `pattern_handle` came from predicate
    /// pushdown.
    #[inline]
    pub(crate) fn is_pushed_pattern_predicate(
        &self,
        pattern_handle: NodeHandle,
        pred_handle: NodeHandle,
    ) -> bool {
        self.pushed_pattern_predicates
            .contains(&(pattern_handle, pred_handle))
    }

    /// Drains all pushed pattern predicates from the arena (used when importing subarenas).
    #[inline]
    pub(crate) fn take_pushed_pattern_predicates(
        &mut self,
    ) -> std::collections::HashSet<(NodeHandle, NodeHandle)> {
        std::mem::take(&mut self.pushed_pattern_predicates)
    }

    /// Marks `handle` as a dialect-adaptive `selectin_relationship` metadata projection.
    #[inline]
    pub(crate) fn mark_selectin_metadata(
        &mut self,
        handle: NodeHandle,
        kind: SelectInMetadataKind,
    ) {
        self.selectin_metadata.insert(handle.0, kind);
    }

    /// Returns the `selectin_relationship` metadata kind for `handle`, if any.
    #[inline]
    pub(crate) fn selectin_metadata_kind(
        &self,
        handle: NodeHandle,
    ) -> Option<SelectInMetadataKind> {
        self.selectin_metadata.get(&handle.0).copied()
    }

    /// Returns `true` if any node in the arena carries `selectin_relationship` metadata.
    #[inline]
    pub(crate) fn has_selectin_metadata(&self) -> bool {
        !self.selectin_metadata.is_empty()
    }

    /// Iterates over all `(handle, kind)` `selectin_relationship` metadata markers in the arena.
    #[inline]
    pub(crate) fn selectin_metadata_entries(
        &self,
    ) -> impl Iterator<Item = (NodeHandle, SelectInMetadataKind)> + '_ {
        self.selectin_metadata
            .iter()
            .map(|(&idx, &kind)| (NodeHandle(idx), kind))
    }

    /// Drains all `selectin_relationship` metadata markers from the arena (used when importing subarenas).
    #[inline]
    pub(crate) fn take_selectin_metadata(
        &mut self,
    ) -> std::collections::HashMap<u32, SelectInMetadataKind> {
        std::mem::take(&mut self.selectin_metadata)
    }

    /// Returns an immutable slice of all nodes currently stored in the arena.
    #[inline(always)]
    pub fn nodes(&self) -> &[AstNode] {
        &self.nodes
    }

    /// Returns a mutable slice of all nodes currently stored in the arena.
    #[inline(always)]
    pub fn nodes_mut(&mut self) -> &mut [AstNode] {
        &mut self.nodes
    }

    /// Consumes the arena, returning the underlying node vector.
    #[inline(always)]
    pub fn into_nodes(self) -> Vec<AstNode> {
        self.nodes
    }

    /// Returns `true` if the arena contains any mutation AST node (`CREATE`, `MERGE`, `SET`, `DELETE`, `DETACH DELETE`, `REMOVE`).
    pub fn contains_mutation(&self) -> bool {
        self.first_mutation_clause().is_some()
    }

    /// Returns `true` if the arena contains any destructive mutation AST node (`DELETE`, `DETACH DELETE`, `REMOVE`).
    pub fn contains_destructive_mutation(&self) -> bool {
        self.first_destructive_clause().is_some()
    }

    /// Returns the canonical keyword of the first mutation clause in the arena, if any.
    pub fn first_mutation_clause(&self) -> Option<&'static str> {
        crate::governance::ast::first_mutation_clause(self)
    }

    /// Returns the canonical keyword of the first destructive mutation clause in the arena, if any.
    pub fn first_destructive_clause(&self) -> Option<&'static str> {
        crate::governance::ast::first_destructive_clause(self)
    }
}
