//! 32-bit Integer Handle Memory Arena and AST node definitions.

use crate::error::{Error, Result};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use std::fmt;
use voyager_lex::{DialectConfig, LexErrorKind, Lexer, Span, Token, TokenKind, WhitespaceMode};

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

/// Procedure-name prefixes known to write to the graph or schema.
///
/// Unknown procedures are deliberately not blocked client-side; wire-level read-only
/// enforcement remains the backstop for them.
const MUTATING_PROCEDURE_PREFIXES: &[&str] = &[
    "apoc.create.",
    "apoc.merge.",
    "apoc.refactor.",
    "apoc.periodic.commit",
    "apoc.periodic.countdown",
    "apoc.periodic.iterate",
    "apoc.periodic.repeat",
    "apoc.periodic.submit",
    "apoc.nodes.create",
    "apoc.nodes.delete",
    "apoc.schema.assert",
    "apoc.cypher.doit",
    "apoc.cypher.runwrite",
    "apoc.cypher.runmanywrite",
    "apoc.trigger.add",
    "apoc.trigger.drop",
    "apoc.trigger.install",
    "apoc.trigger.remove",
    "apoc.trigger.start",
    "apoc.trigger.stop",
    "apoc.import.",
    "db.create",
    "db.index.fulltext.create",
    "db.index.fulltext.drop",
    "db.index.vector.create",
    "db.index.vector.drop",
    "db.idx.fulltext.create",
    "db.idx.fulltext.drop",
    "db.idx.vector.create",
    "db.idx.vector.drop",
    "db.constraint.create",
    "db.constraint.drop",
    "db.constraints.create",
    "db.constraints.drop",
];

/// Procedure-name prefixes treated as destructive for protected sessions.
const DESTRUCTIVE_PROCEDURE_PREFIXES: &[&str] = &[
    "apoc.periodic.commit",
    "apoc.periodic.countdown",
    "apoc.periodic.iterate",
    "apoc.periodic.repeat",
    "apoc.periodic.submit",
    "apoc.cypher.doit",
    "apoc.cypher.runwrite",
    "apoc.cypher.runmanywrite",
    "apoc.refactor.delete",
    "apoc.refactor.merge",
    "apoc.nodes.delete",
];

fn procedure_full_name(namespace: Option<&str>, procedure: &str) -> String {
    match namespace {
        Some(namespace) if !namespace.is_empty() => format!("{namespace}.{procedure}"),
        _ => procedure.to_string(),
    }
}

fn procedure_last_segment(full: &str) -> &str {
    full.rsplit('.').next().unwrap_or(full)
}

/// Returns `true` when a procedure call is known to mutate graph data or schema.
pub(crate) fn procedure_is_mutating(namespace: Option<&str>, procedure: &str) -> bool {
    let full = procedure_full_name(namespace, procedure).to_ascii_lowercase();
    if MUTATING_PROCEDURE_PREFIXES
        .iter()
        .any(|prefix| full.starts_with(prefix))
    {
        return true;
    }
    if full.ends_with(".write") || full.ends_with(".mutate") {
        return true;
    }
    let last = procedure_last_segment(&full);
    last.starts_with("write")
        || last.starts_with("mutate")
        || last.starts_with("create")
        || last.starts_with("update")
        || last.starts_with("insert")
        || last.starts_with("delete")
        || last.starts_with("detach")
        || last.starts_with("drop")
        || last.starts_with("remove")
        || last.starts_with("purge")
        || last.starts_with("merge")
        || last.starts_with("set")
}

/// Returns `true` when a procedure call is known to destroy data or schema.
pub(crate) fn procedure_is_destructive(namespace: Option<&str>, procedure: &str) -> bool {
    let full = procedure_full_name(namespace, procedure).to_ascii_lowercase();
    if DESTRUCTIVE_PROCEDURE_PREFIXES
        .iter()
        .any(|prefix| full.starts_with(prefix))
    {
        return true;
    }
    let last = procedure_last_segment(&full);
    full.contains(".drop")
        || last.starts_with("delete")
        || last.starts_with("detach")
        || last.starts_with("drop")
        || last.starts_with("remove")
        || last.starts_with("purge")
}

/// Lexical mutation classification for a raw statement string.
///
/// This is the classifier used for bulk plans, whose statements are plain text
/// rather than a built AST. It skips string literals, quoted identifiers and
/// comments before looking for mutating clauses and procedure calls, so text
/// such as a property value containing `DELETE` does not count. Unquoted
/// identifiers are scanned word by word and fail closed: a name such as
/// `delete$` can be reported as a `DELETE` clause, while a `$` that continues
/// an identifier never hides a clause that follows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementMutationInfo {
    /// Whether the statement contains a known mutating clause or procedure.
    pub contains_mutation: bool,
    /// Whether the statement contains a known destructive clause or procedure.
    pub contains_destructive_mutation: bool,
    /// Canonical keyword of the first mutating clause, if any.
    pub mutation_clause: Option<&'static str>,
    /// Canonical keyword of the first destructive clause, if any.
    pub destructive_clause: Option<&'static str>,
    /// Whether at least one known statement or procedure keyword was found.
    ///
    /// `false` means the mutation status could not be determined from the text.
    pub recognized: bool,
}

/// Target query syntax rules used when lexing raw statements for governance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GovernanceSyntax {
    /// PostgreSQL / Apache AGE outer SQL (`standard_conforming_strings = on`;
    /// `cypher()` dollar-quoted bodies are still classified as Cypher).
    Sql,
    /// Cypher engines (Neo4j, Memgraph, FalkorDB) and AGE `cypher()` bodies.
    Cypher,
    /// Target dialect is unknown: run both SQL and Cypher rules and block if either
    /// detects a destructive mutation or cannot classify the statement.
    Unknown,
}

/// Defensive recursion cap for nested `cypher()` governance classification.
///
/// `DialectConfig::CYPHER_AGE_BODY` disables `dollar_quotes`, so public callers
/// recurse at most one level; this constant guards against future preset changes
/// or internal recursive calls.
const MAX_GOVERNANCE_DEPTH: usize = 8;

struct LexedStatement {
    tokens: Vec<Token>,
    line_comments: Vec<Span>,
    saw_nested_block_comment: bool,
    saw_unterminated_block_comment: bool,
    saw_error: bool,
}

/// Lexes `statement` into non-trivia tokens under `dialect`, optionally retaining
/// [`TokenKind::LineComment`] spans for cross-dialect anomaly suppression.
fn lex_statement_tokens(
    statement: &str,
    dialect: DialectConfig,
    collect_line_comments: bool,
) -> LexedStatement {
    let mut tokens = Vec::with_capacity((statement.len() / 4).max(8));
    let mut line_comments = Vec::new();
    let mut saw_nested_block_comment = false;
    let mut saw_unterminated_block_comment = false;
    let mut saw_error = false;

    for tok in Lexer::new(statement, dialect) {
        match tok.kind {
            TokenKind::BlockComment { nested } => {
                if nested {
                    saw_nested_block_comment = true;
                }
            }
            TokenKind::LineComment => {
                if collect_line_comments {
                    line_comments.push(tok.span);
                }
            }
            TokenKind::Whitespace | TokenKind::Newline => {}
            TokenKind::Error(kind) => {
                saw_error = true;
                if kind == LexErrorKind::UnterminatedBlockComment {
                    saw_unterminated_block_comment = true;
                }
                break;
            }
            _ => tokens.push(tok),
        }
    }

    LexedStatement {
        tokens,
        line_comments,
        saw_nested_block_comment,
        saw_unterminated_block_comment,
        saw_error,
    }
}

fn unquote_backtick_ident(raw: &str) -> Option<String> {
    let inner = raw.strip_prefix('`')?.strip_suffix('`')?;
    if inner.contains("``") {
        Some(inner.replace("``", "`"))
    } else {
        Some(inner.to_string())
    }
}

/// Clause keywords that can never name a procedure after `CALL`.
const PROCEDURE_CLAUSE_KEYWORDS: &[&str] = &[
    "ALTER", "AS", "CALL", "CREATE", "DELETE", "DETACH", "DROP", "FINISH", "FOREACH", "INSERT",
    "LIMIT", "LOAD", "MATCH", "MERGE", "OPTIONAL", "ORDER", "REMOVE", "RETURN", "SET", "SHOW",
    "SKIP", "TRUNCATE", "UNION", "UNWIND", "UPDATE", "UPSERT", "USE", "WHERE", "WITH", "YIELD",
];

fn is_procedure_clause_keyword(word: &str) -> bool {
    PROCEDURE_CLAUSE_KEYWORDS.contains(&word.to_ascii_uppercase().as_str())
}

fn parse_statement_procedure(tokens: &[Token], mut index: usize, src: &str) -> (String, usize) {
    let clause_index = index;
    let mut name = String::new();
    while let Some(tok) = tokens.get(index) {
        let segment = match tok.kind {
            TokenKind::Ident => tok.text(src).to_string(),
            TokenKind::QuotedIdent => {
                let Some(unquoted) = unquote_backtick_ident(tok.text(src)) else {
                    break;
                };
                if unquoted.is_empty() {
                    break;
                }
                unquoted
            }
            _ => break,
        };
        if name.is_empty() && tok.kind == TokenKind::Ident && is_procedure_clause_keyword(&segment)
        {
            return (String::new(), clause_index);
        }
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(&segment);
        index += 1;
        if tokens.get(index).is_some_and(|t| t.kind == TokenKind::Dot) {
            index += 1;
        } else {
            break;
        }
    }
    (name, index)
}

fn is_set_clause_terminator(word: &str) -> bool {
    const TERMINATORS: &[&str] = &[
        "MATCH",
        "OPTIONAL",
        "WHERE",
        "WITH",
        "RETURN",
        "UNWIND",
        "CREATE",
        "MERGE",
        "ON",
        "SET",
        "DELETE",
        "DETACH",
        "REMOVE",
        "CALL",
        "FOREACH",
        "UNION",
        "YIELD",
        "ORDER",
        "SKIP",
        "LIMIT",
        "LOAD",
        "FINISH",
        "USE",
        "LET",
        "FILTER",
        "FOR",
        "FROM",
        "INTO",
        "VALUES",
        "RETURNING",
    ];
    TERMINATORS.iter().any(|kw| word.eq_ignore_ascii_case(kw))
}

/// Returns `true` when the `Ident` at `index` is glued to a `$` parameter or a
/// bare `$` token on either side.
///
/// The Cypher lexer splits `$` out of an unquoted identifier (`match$` is
/// `Ident(match)` followed by `Dollar`), while the statement scanner this
/// classifier replaced read `$` as an identifier character. Such an identifier
/// stays one word for clause-boundary detection, so it is not read as a clause
/// keyword.
fn ident_is_dollar_continuation(tokens: &[Token], index: usize) -> bool {
    let Some(tok) = tokens.get(index).filter(|t| t.kind == TokenKind::Ident) else {
        return false;
    };
    let glued = |other: &Token| {
        matches!(
            other.kind,
            TokenKind::Dollar | TokenKind::NamedParam | TokenKind::PositionalParam
        )
    };
    index
        .checked_sub(1)
        .and_then(|prev| tokens.get(prev))
        .is_some_and(|prev| glued(prev) && prev.span.end == tok.span.start)
        || tokens
            .get(index + 1)
            .is_some_and(|next| glued(next) && tok.span.end == next.span.start)
}

/// Returns `true` for a clause word that the flag-only sub-word scan reports as
/// destructive on its own.
fn is_destructive_clause_word(word: &str) -> bool {
    word.eq_ignore_ascii_case("DELETE")
        || word.eq_ignore_ascii_case("REMOVE")
        || word.eq_ignore_ascii_case("DROP")
        || word.eq_ignore_ascii_case("TRUNCATE")
}

fn strip_outer_parens(mut tokens: &[Token]) -> &[Token] {
    loop {
        if tokens.len() < 2
            || tokens[0].kind != TokenKind::LParen
            || tokens[tokens.len() - 1].kind != TokenKind::RParen
        {
            return tokens;
        }
        let mut depth = 0usize;
        let mut wraps_all = true;
        for (offset, tok) in tokens.iter().enumerate() {
            match tok.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && offset + 1 < tokens.len() {
                        wraps_all = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if !wraps_all {
            return tokens;
        }
        tokens = &tokens[1..tokens.len() - 1];
    }
}

/// Splits `tokens` on `separator` at the top level, ignoring separators nested in
/// parentheses, brackets, or braces.
fn split_top_level_tokens(tokens: &[Token], separator: TokenKind) -> Vec<&[Token]> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;

    for (index, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokenKind::LParen => paren += 1,
            TokenKind::RParen => paren = paren.saturating_sub(1),
            TokenKind::LBracket => bracket += 1,
            TokenKind::RBracket => bracket = bracket.saturating_sub(1),
            TokenKind::LBrace => brace += 1,
            TokenKind::RBrace => brace = brace.saturating_sub(1),
            kind if kind == separator && paren == 0 && bracket == 0 && brace == 0 => {
                parts.push(&tokens[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&tokens[start..]);
    parts
}

fn find_top_level_colon(tokens: &[Token]) -> Option<usize> {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;

    for (index, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokenKind::LParen => paren += 1,
            TokenKind::RParen => paren = paren.saturating_sub(1),
            TokenKind::LBracket => bracket += 1,
            TokenKind::RBracket => bracket = bracket.saturating_sub(1),
            TokenKind::LBrace => brace += 1,
            TokenKind::RBrace => brace = brace.saturating_sub(1),
            TokenKind::Colon if paren == 0 && bracket == 0 && brace == 0 => return Some(index),
            _ => {}
        }
    }
    None
}

fn is_string_literal_kind(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::StringLit
            | TokenKind::EscapeStringLit
            | TokenKind::UnicodeStringLit
            | TokenKind::BitStringLit
            | TokenKind::HexStringLit
            | TokenKind::NationalStringLit
            | TokenKind::DollarStringLit { .. }
    )
}

/// Returns `true` when `tokens` is a literal expression that cannot evaluate to `NULL`.
///
/// Parameters, identifiers, quoted SQL identifiers, function calls, and compound
/// expressions are not literals and may evaluate to `NULL`, so they are treated as
/// destructive.
fn is_non_null_literal(tokens: &[Token], src: &str) -> bool {
    if tokens.is_empty() {
        return false;
    }
    if tokens.len() == 1 {
        let tok = tokens[0];
        if is_string_literal_kind(tok.kind)
            || matches!(tok.kind, TokenKind::IntLit | TokenKind::FloatLit)
        {
            return true;
        }
        if tok.kind == TokenKind::Ident {
            let word = tok.text(src);
            return word.eq_ignore_ascii_case("TRUE") || word.eq_ignore_ascii_case("FALSE");
        }
        return false;
    }
    if tokens.len() == 2
        && matches!(tokens[0].kind, TokenKind::Plus | TokenKind::Minus)
        && matches!(tokens[1].kind, TokenKind::IntLit | TokenKind::FloatLit)
    {
        return true;
    }
    if tokens[0].kind == TokenKind::LBracket && tokens[tokens.len() - 1].kind == TokenKind::RBracket
    {
        let inner = &tokens[1..tokens.len() - 1];
        if inner.is_empty() {
            return true;
        }
        return split_top_level_tokens(inner, TokenKind::Comma)
            .into_iter()
            .all(|part| is_non_null_literal(part, src));
    }
    if tokens[0].kind == TokenKind::LBrace && tokens[tokens.len() - 1].kind == TokenKind::RBrace {
        let inner = &tokens[1..tokens.len() - 1];
        if inner.is_empty() {
            return true;
        }
        return split_top_level_tokens(inner, TokenKind::Comma)
            .into_iter()
            .all(|entry| {
                let Some(colon) = find_top_level_colon(entry) else {
                    return false;
                };
                is_non_null_literal(&entry[colon + 1..], src)
            });
    }
    false
}

fn set_map_merge_is_destructive(rhs: &[Token], src: &str) -> bool {
    let value = strip_outer_parens(rhs);
    if value.first().map(|t| t.kind) != Some(TokenKind::LBrace)
        || value.last().map(|t| t.kind) != Some(TokenKind::RBrace)
    {
        return true;
    }
    !is_non_null_literal(value, src)
}

fn set_item_is_destructive(item: &[Token], src: &str, allow_entity_replace: bool) -> bool {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut eq_pos: Option<usize> = None;
    let mut is_plus_eq = false;

    for (i, tok) in item.iter().enumerate() {
        match tok.kind {
            TokenKind::LParen => paren += 1,
            TokenKind::RParen => paren = paren.saturating_sub(1),
            TokenKind::LBracket => bracket += 1,
            TokenKind::RBracket => bracket = bracket.saturating_sub(1),
            TokenKind::LBrace => brace += 1,
            TokenKind::RBrace => brace = brace.saturating_sub(1),
            TokenKind::PlusEq if paren == 0 && bracket == 0 && brace == 0 => {
                is_plus_eq = true;
                eq_pos = Some(i);
                break;
            }
            TokenKind::Colon if paren == 0 && bracket == 0 && brace == 0 => {
                // `SET n:Label` only adds labels.
                return false;
            }
            TokenKind::Eq if paren == 0 && bracket == 0 && brace == 0 => {
                eq_pos = Some(i);
                break;
            }
            _ => {}
        }
    }

    let Some(eq) = eq_pos else {
        return false;
    };
    let lhs = &item[..eq];
    let rhs = &item[eq + 1..];
    let has_property_target = lhs
        .iter()
        .any(|tok| matches!(tok.kind, TokenKind::Dot | TokenKind::LBracket));
    if is_plus_eq {
        if has_property_target {
            // `+=` on a property or element target has no portable merge meaning.
            return true;
        }
        return set_map_merge_is_destructive(rhs, src);
    }
    if has_property_target {
        return !is_non_null_literal(rhs, src);
    }
    allow_entity_replace
}

/// Scans a `SET` clause starting right after `SET`, returning whether any assignment
/// item erases properties (`SET x.p = null`) or replaces an entity (`SET n = ...`),
/// and the next token index after the clause.
fn scan_set_clause_destructive(
    tokens: &[Token],
    start: usize,
    src: &str,
    allow_entity_replace: bool,
) -> (bool, usize) {
    let mut index = start;
    let mut item_start = start;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut destructive = false;

    while index < tokens.len() {
        match tokens[index].kind {
            TokenKind::LParen => {
                paren += 1;
                index += 1;
            }
            TokenKind::RParen => {
                if paren == 0 {
                    if set_item_is_destructive(
                        &tokens[item_start..index],
                        src,
                        allow_entity_replace,
                    ) {
                        destructive = true;
                    }
                    return (destructive, index);
                }
                paren -= 1;
                index += 1;
            }
            TokenKind::LBracket => {
                bracket += 1;
                index += 1;
            }
            TokenKind::RBracket => {
                bracket = bracket.saturating_sub(1);
                index += 1;
            }
            TokenKind::LBrace => {
                brace += 1;
                index += 1;
            }
            TokenKind::RBrace => {
                if brace == 0 {
                    if set_item_is_destructive(
                        &tokens[item_start..index],
                        src,
                        allow_entity_replace,
                    ) {
                        destructive = true;
                    }
                    return (destructive, index);
                }
                brace -= 1;
                index += 1;
            }
            TokenKind::Semicolon if paren == 0 && bracket == 0 && brace == 0 => {
                if set_item_is_destructive(&tokens[item_start..index], src, allow_entity_replace) {
                    destructive = true;
                }
                return (destructive, index);
            }
            TokenKind::Comma if paren == 0 && bracket == 0 && brace == 0 => {
                if set_item_is_destructive(&tokens[item_start..index], src, allow_entity_replace) {
                    destructive = true;
                }
                index += 1;
                item_start = index;
            }
            // A clause word glued to `$` is part of one identifier and does not
            // end the SET clause. Keep its flag-only destructive verdict at item
            // level so the spelling is never weaker than the token scanner it
            // replaced, without scanning unrelated words inside the item.
            TokenKind::Ident
                if paren == 0
                    && bracket == 0
                    && brace == 0
                    && is_set_clause_terminator(tokens[index].text(src))
                    && ident_is_dollar_continuation(tokens, index) =>
            {
                if ascii_ident_subwords(tokens[index].text(src)).any(is_destructive_clause_word) {
                    destructive = true;
                }
                index += 1;
            }
            TokenKind::Ident
                if paren == 0
                    && bracket == 0
                    && brace == 0
                    && is_set_clause_terminator(tokens[index].text(src))
                    && !(tokens[index].text(src).eq_ignore_ascii_case("CALL")
                        && set_word_is_assignment_target(tokens, index + 1)) =>
            {
                if set_item_is_destructive(&tokens[item_start..index], src, allow_entity_replace) {
                    destructive = true;
                }
                return (destructive, index);
            }
            _ => {
                index += 1;
            }
        }
    }

    if set_item_is_destructive(&tokens[item_start..], src, allow_entity_replace) {
        destructive = true;
    }
    (destructive, tokens.len())
}

/// Returns `true` when the `CALL` word before `index` is an assignment target
/// rather than the start of the next clause: it is followed by `.`, `=`, or `+=`.
fn set_word_is_assignment_target(tokens: &[Token], index: usize) -> bool {
    matches!(
        tokens.get(index).map(|t| t.kind),
        Some(TokenKind::Dot | TokenKind::Eq | TokenKind::PlusEq)
    )
}

/// Returns the leading clause of the first data-modifying SQL CTE body.
///
/// SQL data-modifying CTEs look like `WITH name AS (UPDATE ...) SELECT ...`; the
/// leading `WITH` would otherwise hide the mutation from the statement-leading
/// check. `AS MATERIALIZED (...)` and `AS NOT MATERIALIZED (...)` are accepted.
fn sql_data_modifying_cte_clause(tokens: &[Token], src: &str) -> Option<&'static str> {
    let mut index = 0usize;
    while index < tokens.len() {
        let tok = tokens[index];
        index += 1;
        if tok.kind != TokenKind::Ident || !tok.text(src).eq_ignore_ascii_case("AS") {
            continue;
        }
        let mut open = index;
        if let Some(next) = tokens.get(open).filter(|t| t.kind == TokenKind::Ident) {
            let word = next.text(src);
            if word.eq_ignore_ascii_case("MATERIALIZED") {
                open += 1;
            } else if word.eq_ignore_ascii_case("NOT")
                && tokens.get(open + 1).is_some_and(|t| {
                    t.kind == TokenKind::Ident && t.text(src).eq_ignore_ascii_case("MATERIALIZED")
                })
            {
                open += 2;
            }
        }
        if tokens.get(open).map(|t| t.kind) != Some(TokenKind::LParen) {
            continue;
        }
        if let Some(body_tok) = tokens.get(open + 1).filter(|t| t.kind == TokenKind::Ident) {
            let body = body_tok.text(src);
            if body.eq_ignore_ascii_case("UPDATE") {
                return Some("UPDATE");
            }
            if body.eq_ignore_ascii_case("DELETE") {
                return Some("DELETE");
            }
            if body.eq_ignore_ascii_case("MERGE") {
                return Some("MERGE");
            }
        }
    }
    None
}

/// Returns `true` for an `INSERT ... ON CONFLICT ... DO UPDATE` statement.
fn sql_insert_on_conflict_do_update(tokens: &[Token], src: &str) -> bool {
    let mut index = 0usize;
    let mut saw_on_conflict = false;
    let mut saw_do = false;
    while index < tokens.len() {
        let tok = tokens[index];
        index += 1;
        if tok.kind != TokenKind::Ident {
            continue;
        }
        let word = tok.text(src);
        if word.eq_ignore_ascii_case("ON")
            && tokens.get(index).is_some_and(|t| {
                t.kind == TokenKind::Ident && t.text(src).eq_ignore_ascii_case("CONFLICT")
            })
        {
            saw_on_conflict = true;
            index += 1;
            continue;
        }
        if saw_on_conflict && word.eq_ignore_ascii_case("DO") {
            saw_do = true;
        } else if saw_do && word.eq_ignore_ascii_case("UPDATE") {
            return true;
        }
    }
    false
}

struct MutationScanState {
    allow_entity_replace: bool,
    recognized: bool,
    mutation_clause: Option<&'static str>,
    destructive_clause: Option<&'static str>,
}

impl MutationScanState {
    fn apply_word(
        &mut self,
        word: &str,
        tokens: &[Token],
        mut index: usize,
        src: &str,
        mark_recognized: bool,
    ) -> usize {
        if word.eq_ignore_ascii_case("CALL") {
            if mark_recognized {
                self.recognized = true;
            }
            if let Some((procedure, next)) = parse_statement_detach_procedure(tokens, index, src) {
                // `DETACH` is a clause keyword, but the earlier classifier read
                // a `call` followed by `DETACH` as a call to a procedure named
                // `DETACH` and reported it as destructive. Keep that verdict for
                // this spelling.
                if procedure_is_mutating(None, &procedure) && self.mutation_clause.is_none() {
                    self.mutation_clause = Some("CALL");
                }
                if procedure_is_destructive(None, &procedure) && self.destructive_clause.is_none() {
                    self.destructive_clause = Some("CALL");
                }
                // A dotted `DETACH.<name>` was two tokens to the earlier
                // classifier: it read the leading `DETACH` as a mutating
                // clause and reported the statement as mutating even when the
                // rest of the name is not a mutating procedure. Keep that
                // verdict for this spelling so the dotted form is never
                // weaker than it was.
                if procedure.contains('.') && self.mutation_clause.is_none() {
                    self.mutation_clause = Some("DETACH DELETE");
                }
                return next;
            }
            if !statement_call_starts_clause(tokens, index, src) {
                // `call` used as a name: an ordinary word, so the word that
                // follows is classified as the clause it spells.
                return index;
            }
            let (procedure, next) = parse_statement_procedure(tokens, index, src);
            index = next;
            if !procedure.is_empty() {
                if procedure_is_mutating(None, &procedure) && self.mutation_clause.is_none() {
                    self.mutation_clause = Some("CALL");
                }
                if procedure_is_destructive(None, &procedure) && self.destructive_clause.is_none() {
                    self.destructive_clause = Some("CALL");
                }
            }
        } else if word.eq_ignore_ascii_case("DETACH") {
            if mark_recognized {
                self.recognized = true;
            }
            if tokens.get(index).is_some_and(|t| {
                t.kind == TokenKind::Ident && t.text(src).eq_ignore_ascii_case("DELETE")
            }) {
                index += 1;
                if self.mutation_clause.is_none() {
                    self.mutation_clause = Some("DETACH DELETE");
                }
                if self.destructive_clause.is_none() {
                    self.destructive_clause = Some("DETACH DELETE");
                }
            } else if self.mutation_clause.is_none() {
                self.mutation_clause = Some("DETACH DELETE");
            }
        } else if word.eq_ignore_ascii_case("SET") {
            if mark_recognized {
                self.recognized = true;
            }
            if self.mutation_clause.is_none() {
                self.mutation_clause = Some("SET");
            }
            let (is_destructive, after_set) =
                scan_set_clause_destructive(tokens, index, src, self.allow_entity_replace);
            if is_destructive && self.destructive_clause.is_none() {
                self.destructive_clause = Some("SET");
            }
            index = after_set;
        } else if word.eq_ignore_ascii_case("CREATE") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("CREATE");
        } else if word.eq_ignore_ascii_case("MERGE") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("MERGE");
        } else if word.eq_ignore_ascii_case("INSERT") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("INSERT");
        } else if word.eq_ignore_ascii_case("UPDATE") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("UPDATE");
        } else if word.eq_ignore_ascii_case("UPSERT") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("UPSERT");
        } else if word.eq_ignore_ascii_case("ALTER") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("ALTER");
        } else if word.eq_ignore_ascii_case("DELETE") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("DELETE");
            self.destructive_clause.get_or_insert("DELETE");
        } else if word.eq_ignore_ascii_case("REMOVE") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("REMOVE");
            self.destructive_clause.get_or_insert("REMOVE");
        } else if word.eq_ignore_ascii_case("DROP") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("DROP");
            self.destructive_clause.get_or_insert("DROP");
        } else if word.eq_ignore_ascii_case("TRUNCATE") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("TRUNCATE");
            self.destructive_clause.get_or_insert("TRUNCATE");
        } else if mark_recognized
            && [
                "MATCH", "OPTIONAL", "UNWIND", "RETURN", "WITH", "LET", "FILTER", "FOR", "LOAD",
                "SELECT", "VALUES", "YIELD", "FOREACH", "USING", "WHERE", "ORDER", "SKIP", "LIMIT",
                "AS", "DISTINCT", "UNION", "CASE", "WHEN", "THEN", "ELSE", "END", "SHOW",
                "EXPLAIN", "PROFILE", "CYPHER", "TABLE", "USE",
            ]
            .iter()
            .any(|kw| word.eq_ignore_ascii_case(kw))
        {
            self.recognized = true;
        }
        index
    }

    /// Scans sub-words strictly for mutation/destructive flags without advancing token
    /// cursors, entering `CALL` procedure parsing, or marking the statement recognized.
    fn apply_anomalous_subwords<'a>(&mut self, subwords: impl Iterator<Item = &'a str>) {
        let mut prev_detach = false;
        for sub in subwords {
            if sub.eq_ignore_ascii_case("DETACH") {
                self.mutation_clause.get_or_insert("DETACH DELETE");
                prev_detach = true;
                continue;
            }
            if sub.eq_ignore_ascii_case("DELETE") {
                if prev_detach {
                    self.mutation_clause.get_or_insert("DETACH DELETE");
                    self.destructive_clause.get_or_insert("DETACH DELETE");
                } else {
                    self.mutation_clause.get_or_insert("DELETE");
                    self.destructive_clause.get_or_insert("DELETE");
                }
            } else if sub.eq_ignore_ascii_case("SET") {
                self.mutation_clause.get_or_insert("SET");
                self.destructive_clause.get_or_insert("SET");
            } else if sub.eq_ignore_ascii_case("CREATE") {
                self.mutation_clause.get_or_insert("CREATE");
            } else if sub.eq_ignore_ascii_case("MERGE") {
                self.mutation_clause.get_or_insert("MERGE");
            } else if sub.eq_ignore_ascii_case("INSERT") {
                self.mutation_clause.get_or_insert("INSERT");
            } else if sub.eq_ignore_ascii_case("UPDATE") {
                self.mutation_clause.get_or_insert("UPDATE");
            } else if sub.eq_ignore_ascii_case("UPSERT") {
                self.mutation_clause.get_or_insert("UPSERT");
            } else if sub.eq_ignore_ascii_case("ALTER") {
                self.mutation_clause.get_or_insert("ALTER");
            } else if sub.eq_ignore_ascii_case("REMOVE") {
                self.mutation_clause.get_or_insert("REMOVE");
                self.destructive_clause.get_or_insert("REMOVE");
            } else if sub.eq_ignore_ascii_case("DROP") {
                self.mutation_clause.get_or_insert("DROP");
                self.destructive_clause.get_or_insert("DROP");
            } else if sub.eq_ignore_ascii_case("TRUNCATE") {
                self.mutation_clause.get_or_insert("TRUNCATE");
                self.destructive_clause.get_or_insert("TRUNCATE");
            }
            prev_detach = false;
        }
    }

    /// Runs the flag-only sub-word scan on non-ASCII unquoted identifiers/parameters that
    /// either fail identifier validation or contain a non-alphanumeric character (such as a
    /// combining mark).
    fn apply_non_ascii_token_subwords(&mut self, tok: Token, src: &str, dialect: DialectConfig) {
        match tok.kind {
            TokenKind::Ident => {
                let word = tok.text(src);
                if word.is_ascii() {
                    return;
                }
                if !is_valid_unquoted_ident(word, dialect.dollar_in_ident_cont) {
                    self.apply_anomalous_subwords(ascii_ident_subwords(word));
                } else if word.chars().any(|ch| !ch.is_alphanumeric()) {
                    self.apply_anomalous_subwords(base_statement_word_subwords(word));
                }
            }
            TokenKind::NamedParam => {
                let text = tok.text(src);
                if text.is_ascii() || text.starts_with("$`") {
                    return;
                }
                if !is_valid_named_param(text) {
                    let rest = text.strip_prefix('$').unwrap_or(text);
                    self.apply_anomalous_subwords(ascii_ident_subwords(rest));
                } else {
                    let rest = text.strip_prefix('$').unwrap_or(text);
                    if rest.chars().any(|ch| !ch.is_alphanumeric()) {
                        self.apply_anomalous_subwords(base_statement_word_subwords(text));
                    }
                }
            }
            _ => {}
        }
    }
}

/// Unicode 17.0.0 `Default_Ignorable_Code_Point` ranges from `DerivedCoreProperties.txt`
/// (matching `unicode-ident` 1.0.24's Unicode 17.0.0 tables, with contiguous ranges merged).
const DEFAULT_IGNORABLE_RANGES: &[(char, char)] = &[
    ('\u{00AD}', '\u{00AD}'),
    ('\u{034F}', '\u{034F}'),
    ('\u{061C}', '\u{061C}'),
    ('\u{115F}', '\u{1160}'),
    ('\u{17B4}', '\u{17B5}'),
    ('\u{180B}', '\u{180F}'),
    ('\u{200B}', '\u{200F}'),
    ('\u{202A}', '\u{202E}'),
    ('\u{2060}', '\u{206F}'),
    ('\u{3164}', '\u{3164}'),
    ('\u{FE00}', '\u{FE0F}'),
    ('\u{FEFF}', '\u{FEFF}'),
    ('\u{FFA0}', '\u{FFA0}'),
    ('\u{FFF0}', '\u{FFF8}'),
    ('\u{1BCA0}', '\u{1BCA3}'),
    ('\u{1D173}', '\u{1D17A}'),
    ('\u{E0000}', '\u{E0FFF}'),
];

fn is_default_ignorable(ch: char) -> bool {
    if ch < '\u{00AD}' {
        return false;
    }
    DEFAULT_IGNORABLE_RANGES
        .binary_search_by(|&(start, end)| {
            if ch < start {
                std::cmp::Ordering::Greater
            } else if ch > end {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

fn is_unicode_ident_char(ch: char) -> bool {
    // Reject every `Default_Ignorable_Code_Point` alongside non-`XID_Continue` characters so
    // invisible format/combining/filler code points (U+034F, U+180B..=U+180F, U+200C..=U+200D,
    // U+FE00..=U+FE0F, U+E0100..=U+E01EF, etc.) cannot glue keywords inside unquoted tokens.
    unicode_ident::is_xid_continue(ch) && !is_default_ignorable(ch)
}

fn is_valid_unquoted_ident(word: &str, allow_dollar: bool) -> bool {
    if word.is_ascii() {
        return true;
    }
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let valid_start =
        (unicode_ident::is_xid_start(first) || first == '_' || (allow_dollar && first == '$'))
            && !is_default_ignorable(first);
    valid_start && chars.all(|ch| is_unicode_ident_char(ch) || (allow_dollar && ch == '$'))
}

fn is_valid_named_param(text: &str) -> bool {
    if text.is_ascii() || text.starts_with("$`") {
        return true;
    }
    let rest = text.strip_prefix('$').unwrap_or(text);
    let mut chars = rest.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let valid_start =
        (unicode_ident::is_xid_start(first) || first == '_' || first.is_ascii_digit())
            && !is_default_ignorable(first);
    valid_start && chars.all(is_unicode_ident_char)
}

fn span_is_ignored(span: Span, ignored_spans: &[Span]) -> bool {
    ignored_spans
        .iter()
        .any(|ignored| ignored.start <= span.start && span.end <= ignored.end)
}

fn token_has_lexical_anomaly(
    tok: Token,
    src: &str,
    dialect: DialectConfig,
    ignored_anomaly_spans: &[Span],
) -> bool {
    match tok.kind {
        TokenKind::Ident => {
            !is_valid_unquoted_ident(tok.text(src), dialect.dollar_in_ident_cont)
                && !span_is_ignored(tok.span, ignored_anomaly_spans)
        }
        TokenKind::NamedParam => {
            !is_valid_named_param(tok.text(src))
                && !span_is_ignored(tok.span, ignored_anomaly_spans)
        }
        _ => false,
    }
}

fn collect_cypher_backtick_spans(tokens: &[Token], src: &str) -> Vec<Span> {
    tokens
        .iter()
        .filter(|tok| {
            tok.kind == TokenKind::QuotedIdent
                || (tok.kind == TokenKind::NamedParam && tok.text(src).starts_with("$`"))
        })
        .map(|tok| tok.span)
        .collect()
}

fn collect_sql_dollar_spans(tokens: &[Token]) -> Vec<Span> {
    tokens
        .iter()
        .filter(|tok| matches!(tok.kind, TokenKind::DollarStringLit { .. }))
        .map(|tok| tok.span)
        .collect()
}

fn collect_cypher_ignored_anomaly_spans(cypher: &LexedStatement, src: &str) -> Vec<Span> {
    let mut spans = collect_cypher_backtick_spans(&cypher.tokens, src);
    spans.extend_from_slice(&cypher.line_comments);
    spans
}

fn collect_sql_ignored_anomaly_spans(sql: &LexedStatement) -> Vec<Span> {
    let mut spans = collect_sql_dollar_spans(&sql.tokens);
    spans.extend_from_slice(&sql.line_comments);
    spans
}

/// Returns `true` when `tokens` under a non-dollar-quoting dialect contains a numeric
/// literal immediately adjacent to `$` / `$name` (e.g. `SELECT 1$$INSERT ...$$`), so
/// classifiers fail closed instead of letting `$word` hide inside a `NamedParam`.
fn has_suspicious_dollar_adjacency(
    tokens: &[Token],
    dialect: DialectConfig,
    ignored_anomaly_spans: &[Span],
) -> bool {
    if dialect.dollar_quotes {
        return false;
    }
    tokens.windows(2).any(|pair| {
        let prev = pair[0];
        let curr = pair[1];
        prev.span.end == curr.span.start
            && matches!(prev.kind, TokenKind::IntLit | TokenKind::FloatLit)
            && matches!(curr.kind, TokenKind::Dollar | TokenKind::NamedParam)
            && !span_is_ignored(prev.span, ignored_anomaly_spans)
    })
}

pub(crate) fn ascii_ident_subwords(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|s| !s.is_empty())
}

fn base_statement_word_subwords(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .filter(|s| !s.is_empty())
}

fn classify_tokens_mutations(
    tokens: &[Token],
    src: &str,
    dialect: DialectConfig,
    allow_entity_replace: bool,
    ignored_anomaly_spans: &[Span],
) -> (StatementMutationInfo, bool) {
    let mut index = 0usize;
    let saw_lexical_anomaly =
        has_suspicious_dollar_adjacency(tokens, dialect, ignored_anomaly_spans)
            || tokens
                .iter()
                .any(|&tok| token_has_lexical_anomaly(tok, src, dialect, ignored_anomaly_spans));
    let mut state = MutationScanState {
        allow_entity_replace,
        recognized: false,
        mutation_clause: None,
        destructive_clause: None,
    };

    while index < tokens.len() {
        let tok = tokens[index];
        index += 1;
        let prev_index = index;
        if tok.kind == TokenKind::Ident && tok.text(src).is_ascii() {
            index = state.apply_word(tok.text(src), tokens, index, src, true);
        } else {
            state.apply_non_ascii_token_subwords(tok, src, dialect);
        }
        if index > prev_index {
            for &skipped in &tokens[prev_index..index] {
                state.apply_non_ascii_token_subwords(skipped, src, dialect);
            }
        }
    }

    if !allow_entity_replace && state.destructive_clause.is_none() {
        if let Some(clause) = sql_data_modifying_cte_clause(tokens, src) {
            state.destructive_clause = Some(clause);
        } else if sql_insert_on_conflict_do_update(tokens, src) {
            state.destructive_clause = Some("UPDATE");
        }
    }

    let info = StatementMutationInfo {
        contains_mutation: state.mutation_clause.is_some(),
        contains_destructive_mutation: state.destructive_clause.is_some(),
        mutation_clause: state.mutation_clause,
        destructive_clause: state.destructive_clause,
        recognized: state.recognized && !saw_lexical_anomaly,
    };
    (info, saw_lexical_anomaly)
}

fn sql_postgres_with_cypher_whitespace() -> DialectConfig {
    let mut cfg = DialectConfig::SQL_POSTGRES;
    cfg.whitespace_mode = WhitespaceMode::Unicode;
    cfg
}

fn contains_cypher_only_whitespace(statement: &str) -> bool {
    statement
        .chars()
        .any(|c| !c.is_ascii() && c.is_whitespace())
}

fn merge_sql_cypher_whitespace_fallback(
    sql: StatementMutationInfo,
    sql_dual: StatementMutationInfo,
) -> StatementMutationInfo {
    StatementMutationInfo {
        contains_mutation: sql.contains_mutation || sql_dual.contains_mutation,
        contains_destructive_mutation: sql.contains_destructive_mutation
            || sql_dual.contains_destructive_mutation,
        mutation_clause: sql.mutation_clause.or(sql_dual.mutation_clause),
        destructive_clause: sql.destructive_clause.or(sql_dual.destructive_clause),
        recognized: sql.recognized || sql_dual.recognized,
    }
}

fn merge_dual_dialect_info(
    sql: StatementMutationInfo,
    cypher: StatementMutationInfo,
) -> StatementMutationInfo {
    StatementMutationInfo {
        contains_mutation: sql.contains_mutation || cypher.contains_mutation,
        contains_destructive_mutation: sql.contains_destructive_mutation
            || cypher.contains_destructive_mutation,
        mutation_clause: sql.mutation_clause.or(cypher.mutation_clause),
        destructive_clause: sql.destructive_clause.or(cypher.destructive_clause),
        recognized: sql.recognized && cypher.recognized,
    }
}

/// Decodes the `\uXXXX` escapes that Cypher engines process before tokenizing.
///
/// Neo4j applies the escapes to the whole query text, so a keyword or an
/// identifier boundary can be spelled with them. A backslash is only an escape
/// before `u`; every other backslash and the character after it are copied
/// unchanged, which keeps `\\u0044` from decoding. Malformed escapes are kept
/// as written because they cannot spell a clause keyword the way Cypher engines
/// read them. Returns `None` when the text contains no complete escape or the
/// decoded text does not tokenize as Cypher, so such a decoding is not
/// classified.
pub(crate) fn decode_cypher_unicode_escapes(statement: &str) -> Option<String> {
    if !statement.contains("\\u") {
        return None;
    }
    let chars: Vec<char> = statement.chars().collect();
    let mut decoded = String::with_capacity(statement.len());
    let mut changed = false;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\\' {
            if chars.get(index + 1) == Some(&'u') {
                if let Some(decoded_ch) = decode_cypher_unicode_escape_at(&chars, index) {
                    decoded.push(decoded_ch);
                    index += decoded_ch.len_utf16() * 6;
                    changed = true;
                    continue;
                }
            }
            decoded.push(ch);
            index += 1;
            if let Some(next) = chars.get(index) {
                decoded.push(*next);
                index += 1;
            }
            continue;
        }
        decoded.push(ch);
        index += 1;
    }
    if !changed || lex_statement_tokens(&decoded, DialectConfig::CYPHER_NEO4J, true).saw_error {
        return None;
    }
    Some(decoded)
}

/// Decodes one `\uXXXX` or surrogate-pair escape starting at `index`.
fn decode_cypher_unicode_escape_at(chars: &[char], index: usize) -> Option<char> {
    let code_unit = |start: usize| -> Option<u32> {
        let hex: String = chars.get(start..start + 4)?.iter().collect();
        if !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(&hex, 16).ok()
    };
    let high = code_unit(index + 2)?;
    if (0xD800..=0xDBFF).contains(&high) {
        if chars.get(index + 6) != Some(&'\\') || chars.get(index + 7) != Some(&'u') {
            return None;
        }
        let low = code_unit(index + 8)?;
        if (0xDC00..=0xDFFF).contains(&low) {
            let combined = 0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00);
            return char::from_u32(combined);
        }
        return None;
    }
    char::from_u32(high)
}

/// Merges the Cypher reading of the written text with the reading of its
/// decoded form.
///
/// Invariant: the decoded reading can only add mutation and destructive flags.
/// It never removes a flag and never lowers `recognized`; `recognized` is taken
/// from the written reading. No property of the decoded reading (`recognized`,
/// a lexical anomaly, a SQL dollar-quoted span, or a parse failure) may discard
/// the flags it detected. A decoded reading that is odd can therefore contribute
/// no `recognized` change, but it still contributes every flag it found.
fn merge_cypher_readings(
    original: StatementMutationInfo,
    decoded: StatementMutationInfo,
) -> StatementMutationInfo {
    StatementMutationInfo {
        contains_mutation: original.contains_mutation || decoded.contains_mutation,
        contains_destructive_mutation: original.contains_destructive_mutation
            || decoded.contains_destructive_mutation,
        mutation_clause: original.mutation_clause.or(decoded.mutation_clause),
        destructive_clause: original.destructive_clause.or(decoded.destructive_clause),
        recognized: original.recognized,
    }
}

/// Classifies the Cypher reading of `statement` without decoding escapes.
fn classify_cypher_reading(statement: &str) -> StatementMutationInfo {
    let cypher = lex_statement_tokens(statement, DialectConfig::CYPHER_NEO4J, true);
    if cypher.saw_error {
        return unrecognized_statement_info();
    }
    let sql = lex_statement_tokens(statement, DialectConfig::SQL_POSTGRES, true);
    let sql_ignored_spans = if sql.saw_error {
        Vec::new()
    } else {
        collect_sql_ignored_anomaly_spans(&sql)
    };
    classify_tokens_mutations(
        &cypher.tokens,
        statement,
        DialectConfig::CYPHER_NEO4J,
        true,
        &sql_ignored_spans,
    )
    .0
}

/// Classifies a raw statement's mutation footprint without executing it.
///
/// Statements with no recognized SQL/Cypher keyword return `recognized: false`;
/// callers that need a fail-closed policy can reject those. Block comments that
/// nest or never terminate are also unrecognized in this function, because
/// Cypher ends a block comment at the first `*/` while PostgreSQL nests comments,
/// so the remaining text cannot be classified safely for both engines; every
/// flag either reading found is still reported, including when the text has no
/// escape. Cypher text is also read with its `\uXXXX` escapes decoded.
/// Invariant: the decoded Cypher reading can only add mutation and destructive
/// flags; it never removes a flag and never lowers `recognized`, and none of its
/// properties (`recognized`, a lexical anomaly, a SQL dollar-quoted span, or a
/// parse failure) discards a detected flag. The governance entry points apply
/// their own rule: [`classify_statement_governance_for_syntax`] with
/// [`GovernanceSyntax::Cypher`] keeps `recognized` from the written Cypher
/// reading.
pub fn classify_statement_mutations(statement: &str) -> StatementMutationInfo {
    classify_statement_mutations_impl(statement, true)
}

fn classify_statement_mutations_impl(
    statement: &str,
    decode_cypher_escapes: bool,
) -> StatementMutationInfo {
    let sql = lex_statement_tokens(statement, DialectConfig::SQL_POSTGRES, true);
    let sql_block_comment_ambiguous =
        sql.saw_nested_block_comment || sql.saw_unterminated_block_comment;
    let cypher = lex_statement_tokens(statement, DialectConfig::CYPHER_NEO4J, true);

    let cypher_ignored_spans = if cypher.saw_error {
        Vec::new()
    } else {
        collect_cypher_ignored_anomaly_spans(&cypher, statement)
    };
    let sql_ignored_spans = if sql.saw_error {
        Vec::new()
    } else {
        collect_sql_ignored_anomaly_spans(&sql)
    };

    let mut sql_info = if sql.saw_error {
        unrecognized_statement_info()
    } else {
        classify_tokens_mutations(
            &sql.tokens,
            statement,
            DialectConfig::SQL_POSTGRES,
            false,
            &cypher_ignored_spans,
        )
        .0
    };

    let mut cypher_info = if cypher.saw_error {
        unrecognized_statement_info()
    } else {
        classify_tokens_mutations(
            &cypher.tokens,
            statement,
            DialectConfig::CYPHER_NEO4J,
            true,
            &sql_ignored_spans,
        )
        .0
    };
    if decode_cypher_escapes && let Some(decoded) = decode_cypher_unicode_escapes(statement) {
        cypher_info = merge_cypher_readings(cypher_info, classify_cypher_reading(&decoded));
    }

    if sql_block_comment_ambiguous {
        // Cypher ends a block comment at the first `*/` while PostgreSQL nests
        // them, so the two readings can disagree about the text that remains.
        // Keep every flag either reading (written or decoded) found, but never
        // report text whose comment boundaries are ambiguous as recognized.
        let mut merged = merge_dual_dialect_info(sql_info, cypher_info);
        merged.recognized = false;
        return merged;
    }

    if !sql_info.recognized
        && !sql.saw_error
        && cypher_info.recognized
        && contains_cypher_only_whitespace(statement)
    {
        let sql_dual_cfg = sql_postgres_with_cypher_whitespace();
        let sql_dual_lex = lex_statement_tokens(statement, sql_dual_cfg, true);
        if !sql_dual_lex.saw_error
            && !sql_dual_lex.saw_nested_block_comment
            && !sql_dual_lex.saw_unterminated_block_comment
        {
            let sql_dual_info = classify_tokens_mutations(
                &sql_dual_lex.tokens,
                statement,
                sql_dual_cfg,
                false,
                &cypher_ignored_spans,
            )
            .0;
            sql_info = merge_sql_cypher_whitespace_fallback(sql_info, sql_dual_info);
        }
    }

    merge_dual_dialect_info(sql_info, cypher_info)
}

/// Statement-leading keywords that are known to start a read-only query.
const READ_STATEMENT_KEYWORDS: &[&str] = &[
    "MATCH", "OPTIONAL", "UNWIND", "RETURN", "WITH", "SELECT", "VALUES", "SHOW", "EXPLAIN",
    "TABLE", "USE", "LET", "FILTER", "FOR", "INSERT",
];

/// Exact procedure names that are known to read data or schema without writing it.
const READ_ONLY_PROCEDURES: &[&str] = &[
    // Neo4j and FalkorDB inspection and search procedures.
    "db.awaitIndex",
    "db.awaitIndexes",
    "db.constraints",
    "db.indexDetails",
    "db.indexes",
    "db.index.fulltext.queryNodes",
    "db.index.fulltext.queryRelationships",
    "db.index.vector.queryNodes",
    "db.index.vector.queryRelationships",
    "db.idx.fulltext.queryNodes",
    "db.idx.vector.queryNodes",
    "db.info",
    "db.labels",
    "db.ping",
    "db.propertyKeys",
    "db.relationshipTypes",
    "db.schema.nodeTypeProperties",
    "db.schema.relTypeProperties",
    "db.schema.visualization",
    "db.stats.retrieve",
    "dbms.cluster.overview",
    "dbms.components",
    "dbms.functions",
    "dbms.listConfig",
    "dbms.listConnections",
    "dbms.listQueries",
    "dbms.listTransactions",
    "dbms.procedures",
    "dbms.routing.getRoutingTable",
    "dbms.showCurrentUser",
    // Memgraph inspection and search procedures.
    "mg.functions",
    "mg.procedures",
    "schema.node_type_properties",
    "schema.rel_type_properties",
    "vector_search.search",
];

/// Procedure-name prefixes whose calls are known not to write graph data or schema.
///
/// Each family must contain only read-only procedures; families with a mutating
/// member (for example `apoc.index`, which can add and remove index entries) are
/// deliberately absent.
const READ_ONLY_PROCEDURE_PREFIXES: &[&str] = &[
    "apoc.meta",
    "apoc.help",
    "apoc.version",
    "apoc.coll",
    "apoc.text",
    "apoc.convert",
    "apoc.date",
    "apoc.map",
    "apoc.number",
    "apoc.path",
    "apoc.algo",
];

fn procedure_is_known_read(procedure: &str) -> bool {
    let full = procedure.to_ascii_lowercase();
    if full.is_empty()
        || procedure_is_mutating(None, &full)
        || procedure_is_destructive(None, &full)
    {
        return false;
    }
    if READ_ONLY_PROCEDURES
        .iter()
        .any(|name| full.eq_ignore_ascii_case(name))
    {
        return true;
    }
    if full.starts_with("text_search.search") {
        return true;
    }
    READ_ONLY_PROCEDURE_PREFIXES.iter().any(|prefix| {
        full == *prefix
            || full
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

fn skip_balanced_token_delimiters(
    tokens: &[Token],
    open_index: usize,
    open: TokenKind,
    close: TokenKind,
) -> Option<usize> {
    if tokens.get(open_index).map(|t| t.kind) != Some(open) {
        return None;
    }
    let mut depth = 1usize;
    let mut index = open_index + 1;
    while index < tokens.len() {
        let kind = tokens[index].kind;
        if kind == open {
            depth += 1;
        } else if kind == close {
            depth -= 1;
            if depth == 0 {
                return Some(index + 1);
            }
        }
        index += 1;
    }
    None
}

/// Returns `true` when every procedure call in `tokens` is on the read-only allowlist.
///
/// A `CALL` can appear after `UNION`, `WITH`, `MATCH` or any other clause, so every
/// occurrence is checked. `CALL { ... }` and `CALL (vars) { ... }` are subqueries
/// rather than procedure calls; their inner clauses and calls are still checked.
fn statement_calls_are_known_reads(tokens: &[Token], src: &str) -> bool {
    let mut index = 0usize;
    while index < tokens.len() {
        let tok = tokens[index];
        index += 1;
        if tok.kind != TokenKind::Ident || !tok.text(src).eq_ignore_ascii_case("CALL") {
            continue;
        }
        if let Some(next) = tokens.get(index) {
            if next.kind == TokenKind::LBrace {
                continue;
            }
            if next.kind == TokenKind::LParen
                && let Some(after_paren) = skip_balanced_token_delimiters(
                    tokens,
                    index,
                    TokenKind::LParen,
                    TokenKind::RParen,
                )
                && tokens.get(after_paren).map(|t| t.kind) == Some(TokenKind::LBrace)
            {
                index = after_paren + 1;
                continue;
            }
        }
        let (procedure, after) = parse_statement_procedure(tokens, index, src);
        if procedure.is_empty() {
            if tokens.get(index).is_some_and(|t| {
                t.kind == TokenKind::QuotedIdent
                    && tokens.get(index + 1).is_some_and(|n| {
                        n.kind == TokenKind::LParen
                            || (n.kind == TokenKind::Ident
                                && n.text(src).eq_ignore_ascii_case("YIELD"))
                    })
            }) {
                return false;
            }
            continue;
        }
        if !statement_procedure_call_follows(tokens, after, src) {
            continue;
        }
        if !procedure_is_known_read(&procedure) {
            return false;
        }
        index = after;
    }
    true
}

/// Returns `true` when the name parsed after `CALL` is followed by a procedure-call
/// shape (`(`, `YIELD`, a statement end) rather than being an identifier that only
/// happens to be spelled `call`.
fn statement_procedure_call_follows(tokens: &[Token], index: usize, src: &str) -> bool {
    let Some(tok) = tokens.get(index) else {
        return true;
    };
    matches!(tok.kind, TokenKind::LParen | TokenKind::Semicolon)
        || (tok.kind == TokenKind::Ident && tok.text(src).eq_ignore_ascii_case("YIELD"))
}

/// Parses a procedure name after `CALL` when its first segment is `DETACH`.
///
/// `DETACH` is a clause keyword, so `parse_statement_procedure` refuses it as a
/// procedure name. The earlier classifier accepted it and reported a destructive
/// call, so this keeps that verdict without changing the shared parser.
///
/// A dotted `DETACH.<name>` is returned as the whole name, so a real procedure
/// call keeps the verdict of the name. When that name is not itself a mutating
/// procedure, the caller also keeps the earlier classifier's `DETACH` mutation
/// verdict for the leading word, so the dotted spelling is never weaker than it
/// was.
fn parse_statement_detach_procedure(
    tokens: &[Token],
    index: usize,
    src: &str,
) -> Option<(String, usize)> {
    let tok = tokens.get(index)?;
    if tok.kind != TokenKind::Ident || !tok.text(src).eq_ignore_ascii_case("DETACH") {
        return None;
    }
    if tokens.get(index + 1).map(|t| t.kind) == Some(TokenKind::Dot) {
        let (rest, end) = parse_statement_procedure(tokens, index + 2, src);
        if !rest.is_empty() {
            return Some((format!("DETACH.{rest}"), end));
        }
    }
    Some(("DETACH".to_string(), index + 1))
}

/// Returns `true` when the `call` word before `index` starts a procedure
/// clause rather than being an identifier or alias that happens to be spelled
/// `call`.
///
/// A procedure clause is either a subquery (`CALL { ... }` or `CALL (vars) { ... }`)
/// or a procedure name followed by an argument list or by the end of a standalone
/// call (`;`, end of statement, `YIELD`, or a following clause keyword).
fn statement_call_starts_clause(tokens: &[Token], index: usize, src: &str) -> bool {
    let Some(tok) = tokens.get(index) else {
        return false;
    };
    if tok.kind == TokenKind::LBrace {
        return true;
    }
    if tok.kind == TokenKind::LParen {
        let Some(after_paren) =
            skip_balanced_token_delimiters(tokens, index, TokenKind::LParen, TokenKind::RParen)
        else {
            return false;
        };
        return tokens.get(after_paren).map(|t| t.kind) == Some(TokenKind::LBrace);
    }
    let (procedure, after) = parse_statement_procedure(tokens, index, src);
    if procedure.is_empty() {
        return false;
    }
    statement_standalone_call_ends(tokens, after, src)
}

/// Returns `true` when the name parsed after `CALL` is followed by an argument
/// list, `;`, end of statement, `YIELD`, or the next clause keyword.
fn statement_standalone_call_ends(tokens: &[Token], mut index: usize, src: &str) -> bool {
    while let Some(tok) = tokens.get(index) {
        if tok.kind == TokenKind::QuotedIdent
            || tok.kind == TokenKind::Dollar
            || is_string_literal_kind(tok.kind)
        {
            index += 1;
            continue;
        }
        break;
    }
    let Some(tok) = tokens.get(index) else {
        return true;
    };
    if matches!(tok.kind, TokenKind::LParen | TokenKind::Semicolon) {
        return true;
    }
    tok.kind == TokenKind::Ident
        && (tok.text(src).eq_ignore_ascii_case("YIELD")
            || is_procedure_clause_keyword(tok.text(src)))
}

/// Returns the token index range `(start, end)` of the second argument, which is where
/// AGE `cypher(<graph>, <query>)` puts the query.
fn age_cypher_second_argument_tokens(tokens: &[Token], open: usize) -> Option<(usize, usize)> {
    let mut index = open + 1;
    let mut depth = 1usize;
    let mut argument = 0usize;
    let mut argument_start = index;
    while index < tokens.len() {
        match tokens[index].kind {
            TokenKind::LParen => {
                depth += 1;
            }
            TokenKind::RParen => {
                depth -= 1;
                if depth == 0 {
                    return (argument == 1 && argument_start < index)
                        .then_some((argument_start, index));
                }
            }
            TokenKind::Comma if depth == 1 => {
                if argument == 1 {
                    return (argument_start < index).then_some((argument_start, index));
                }
                argument += 1;
                argument_start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// Returns the token [`Span`]s of every dollar-quoted part of an AGE
/// `cypher(<graph>, $$...$$ ...)` query argument.
///
/// Both `cypher(...)` and `ag_catalog.cypher(...)` are recognized. The graph
/// argument may be a string literal, a parameter or a nested expression. A
/// query built by concatenating several dollar-quoted parts is classified part
/// by part rather than only when the whole argument is one literal.
fn age_cypher_body_spans(tokens: &[Token], src: &str) -> Vec<Span> {
    let mut spans = Vec::new();
    for (index, tok) in tokens.iter().enumerate() {
        if tok.kind != TokenKind::Ident || !tok.text(src).eq_ignore_ascii_case("cypher") {
            continue;
        }
        let open = index + 1;
        if tokens.get(open).map(|t| t.kind) != Some(TokenKind::LParen) {
            continue;
        }
        let Some((arg_start, arg_end)) = age_cypher_second_argument_tokens(tokens, open) else {
            continue;
        };
        for arg_tok in &tokens[arg_start..arg_end] {
            if matches!(arg_tok.kind, TokenKind::DollarStringLit { .. }) {
                spans.push(arg_tok.span);
            }
        }
    }
    spans
}

fn is_cypher_version_token(tokens: &[Token], index: usize, src: &str) -> bool {
    let Some(tok) = tokens.get(index) else {
        return false;
    };
    if !matches!(tok.kind, TokenKind::IntLit | TokenKind::FloatLit) {
        return false;
    }
    let text = tok.text(src);
    if !text.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || !text.bytes().any(|b| b.is_ascii_digit())
    {
        return false;
    }
    if let Some(next) = tokens.get(index + 1)
        && next.span.start == tok.span.end
        && next.kind != TokenKind::Semicolon
    {
        return false;
    }
    true
}

/// Returns `true` when every top-level statement in `tokens` starts with a known
/// read keyword, a `CALL { ... }` subquery whose inner statement is also a known
/// read, a `CYPHER <version>` / `PROFILE` prefix followed by a known read, or a
/// known non-mutating procedure call.
fn leading_tokens_are_known_read(tokens: &[Token], src: &str) -> bool {
    let mut index = 0usize;
    let mut expecting_leading = true;
    let mut consumed_prefix = false;
    let mut saw_statement = false;

    while index < tokens.len() {
        let tok = tokens[index];
        if tok.kind == TokenKind::Semicolon {
            if consumed_prefix {
                return false;
            }
            expecting_leading = true;
            index += 1;
            continue;
        }
        if tok.kind == TokenKind::Ident {
            let word = tok.text(src);
            index += 1;
            if expecting_leading {
                if word.eq_ignore_ascii_case("CYPHER") {
                    if !is_cypher_version_token(tokens, index, src) {
                        return false;
                    }
                    index += 1;
                    consumed_prefix = true;
                    continue;
                }
                if word.eq_ignore_ascii_case("PROFILE") {
                    consumed_prefix = true;
                    continue;
                }
                consumed_prefix = false;
                expecting_leading = false;
                saw_statement = true;

                if word.eq_ignore_ascii_case("CALL") {
                    if let Some(next) = tokens.get(index) {
                        if next.kind == TokenKind::LBrace {
                            let Some(after_brace) = skip_balanced_token_delimiters(
                                tokens,
                                index,
                                TokenKind::LBrace,
                                TokenKind::RBrace,
                            ) else {
                                return false;
                            };
                            if !leading_tokens_are_known_read(
                                &tokens[index + 1..after_brace - 1],
                                src,
                            ) {
                                return false;
                            }
                            index = after_brace;
                            continue;
                        }
                        if next.kind == TokenKind::LParen {
                            let Some(after_paren) = skip_balanced_token_delimiters(
                                tokens,
                                index,
                                TokenKind::LParen,
                                TokenKind::RParen,
                            ) else {
                                return false;
                            };
                            if tokens.get(after_paren).map(|t| t.kind) == Some(TokenKind::LBrace) {
                                let Some(after_brace) = skip_balanced_token_delimiters(
                                    tokens,
                                    after_paren,
                                    TokenKind::LBrace,
                                    TokenKind::RBrace,
                                ) else {
                                    return false;
                                };
                                if !leading_tokens_are_known_read(
                                    &tokens[after_paren + 1..after_brace - 1],
                                    src,
                                ) {
                                    return false;
                                }
                                index = after_brace;
                                continue;
                            }
                            return false;
                        }
                    }
                    let (procedure, next) = parse_statement_procedure(tokens, index, src);
                    index = next;
                    if !procedure_is_known_read(&procedure) {
                        return false;
                    }
                } else if !READ_STATEMENT_KEYWORDS
                    .iter()
                    .any(|kw| word.eq_ignore_ascii_case(kw))
                {
                    return false;
                }
            }
            continue;
        }
        if expecting_leading {
            return false;
        }
        index += 1;
    }

    saw_statement && !consumed_prefix
}

/// Classifies a raw statement for fail-closed protected-profile governance using
/// conservative rules for both SQL and Cypher targets.
pub fn classify_statement_governance(statement: &str) -> StatementMutationInfo {
    classify_statement_governance_for_syntax(statement, GovernanceSyntax::Unknown)
}

/// Classifies a raw statement for fail-closed protected-profile governance under
/// the target engine's lexical rules (`Sql`, `Cypher`, or `Unknown` to require both).
///
/// `Cypher` merges the written and decoded Cypher readings and keeps `recognized`
/// from the written Cypher reading, unlike [`classify_statement_mutations`],
/// which reports an ambiguous block comment as unrecognized. The decoded reading
/// still only adds mutation and destructive flags.
pub fn classify_statement_governance_for_syntax(
    statement: &str,
    syntax: GovernanceSyntax,
) -> StatementMutationInfo {
    match syntax {
        GovernanceSyntax::Sql => classify_statement_governance_for_dialect(
            statement,
            DialectConfig::SQL_POSTGRES,
            false,
            0,
        ),
        GovernanceSyntax::Cypher => {
            let info = classify_statement_governance_for_dialect(
                statement,
                DialectConfig::CYPHER_NEO4J,
                false,
                0,
            );
            let Some(decoded) = decode_cypher_unicode_escapes(statement) else {
                return info;
            };
            merge_cypher_readings(
                info,
                classify_statement_governance_for_dialect(
                    &decoded,
                    DialectConfig::CYPHER_NEO4J,
                    false,
                    0,
                ),
            )
        }
        GovernanceSyntax::Unknown => {
            let sql_lex = lex_statement_tokens(statement, DialectConfig::SQL_POSTGRES, true);
            let cypher_lex = lex_statement_tokens(statement, DialectConfig::CYPHER_NEO4J, true);

            let cypher_ignored_spans = if cypher_lex.saw_error {
                Vec::new()
            } else {
                collect_cypher_ignored_anomaly_spans(&cypher_lex, statement)
            };
            let sql_ignored_spans = if sql_lex.saw_error {
                Vec::new()
            } else {
                collect_sql_ignored_anomaly_spans(&sql_lex)
            };

            let mut sql = if sql_lex.saw_error {
                unrecognized_statement_info()
            } else {
                classify_tokens_governance_for_dialect(
                    statement,
                    DialectConfig::SQL_POSTGRES,
                    &sql_lex.tokens,
                    sql_lex.saw_nested_block_comment,
                    true,
                    0,
                    &cypher_ignored_spans,
                )
            };
            let mut cypher = if cypher_lex.saw_error {
                unrecognized_statement_info()
            } else {
                classify_tokens_governance_for_dialect(
                    statement,
                    DialectConfig::CYPHER_NEO4J,
                    &cypher_lex.tokens,
                    cypher_lex.saw_nested_block_comment,
                    true,
                    0,
                    &sql_ignored_spans,
                )
            };
            if let Some(decoded) = decode_cypher_unicode_escapes(statement) {
                cypher = merge_cypher_readings(
                    cypher,
                    classify_statement_governance_for_dialect(
                        &decoded,
                        DialectConfig::CYPHER_NEO4J,
                        true,
                        0,
                    ),
                );
            }
            if !sql.recognized
                && !sql_lex.saw_error
                && !sql_lex.saw_nested_block_comment
                && cypher.recognized
                && contains_cypher_only_whitespace(statement)
            {
                let sql_dual_cfg = sql_postgres_with_cypher_whitespace();
                let sql_dual_lex = lex_statement_tokens(statement, sql_dual_cfg, true);
                if !sql_dual_lex.saw_error && !sql_dual_lex.saw_nested_block_comment {
                    let sql_dual = classify_tokens_governance_for_dialect(
                        statement,
                        sql_dual_cfg,
                        &sql_dual_lex.tokens,
                        sql_dual_lex.saw_nested_block_comment,
                        true,
                        0,
                        &cypher_ignored_spans,
                    );
                    sql = merge_sql_cypher_whitespace_fallback(sql, sql_dual);
                }
            }
            merge_dual_dialect_info(sql, cypher)
        }
    }
}

/// Classifies the Cypher governance reading of text whose `\uXXXX` escapes were
/// already decoded.
///
/// Unlike [`classify_statement_governance_for_syntax`] with
/// [`GovernanceSyntax::Cypher`], this does not decode the text again, so a caller
/// that decoded once sees the same single-pass reading the engine applies.
#[cfg(feature = "serde")]
pub(crate) fn classify_cypher_governance_reading(statement: &str) -> StatementMutationInfo {
    classify_statement_governance_for_dialect(statement, DialectConfig::CYPHER_NEO4J, false, 0)
}

fn unrecognized_statement_info() -> StatementMutationInfo {
    StatementMutationInfo {
        contains_mutation: false,
        contains_destructive_mutation: false,
        mutation_clause: None,
        destructive_clause: None,
        recognized: false,
    }
}

fn classify_statement_governance_for_dialect(
    statement: &str,
    dialect: DialectConfig,
    reject_nested_block_comments: bool,
    depth: usize,
) -> StatementMutationInfo {
    if depth > MAX_GOVERNANCE_DEPTH {
        return unrecognized_statement_info();
    }
    let lexed = lex_statement_tokens(statement, dialect, false);
    if lexed.saw_error {
        return unrecognized_statement_info();
    }
    classify_tokens_governance_for_dialect(
        statement,
        dialect,
        &lexed.tokens,
        lexed.saw_nested_block_comment,
        reject_nested_block_comments,
        depth,
        &[],
    )
}

fn classify_tokens_governance_for_dialect(
    statement: &str,
    dialect: DialectConfig,
    tokens: &[Token],
    saw_nested_block_comment: bool,
    reject_nested_block_comments: bool,
    depth: usize,
    ignored_anomaly_spans: &[Span],
) -> StatementMutationInfo {
    if depth > MAX_GOVERNANCE_DEPTH {
        return unrecognized_statement_info();
    }

    let allow_entity_replace = !dialect.dollar_quotes;
    let (mut mutations, saw_lexical_anomaly) = classify_tokens_mutations(
        tokens,
        statement,
        dialect,
        allow_entity_replace,
        ignored_anomaly_spans,
    );
    let mut recognized = (!reject_nested_block_comments || !saw_nested_block_comment)
        && !saw_lexical_anomaly
        && leading_tokens_are_known_read(tokens, statement)
        && statement_calls_are_known_reads(tokens, statement);

    if dialect.dollar_quotes {
        let age_bodies = age_cypher_body_spans(tokens, statement);
        for tok in tokens {
            let TokenKind::DollarStringLit { tag_len } = tok.kind else {
                continue;
            };
            let body_start = tok.span.start as usize + tag_len as usize;
            let body_end = tok.span.end as usize - tag_len as usize;
            let body = &statement[body_start..body_end];
            if age_bodies.contains(&tok.span) {
                let body_info = classify_statement_governance_for_dialect(
                    body,
                    DialectConfig::CYPHER_AGE_BODY,
                    reject_nested_block_comments,
                    depth + 1,
                );
                if body_info.contains_destructive_mutation {
                    mutations.contains_destructive_mutation = true;
                    if mutations.destructive_clause.is_none() {
                        mutations.destructive_clause = body_info.destructive_clause;
                    }
                }
                if body_info.contains_mutation {
                    mutations.contains_mutation = true;
                    if mutations.mutation_clause.is_none() {
                        mutations.mutation_clause = body_info.mutation_clause;
                    }
                }
                if !body_info.recognized {
                    recognized = false;
                }
            } else {
                // Any other dollar-quoted body is opaque, but a destructive
                // clause inside it must fail closed rather than hide. The body is
                // SQL text, so Cypher unicode escapes are not decoded here.
                let body_info = classify_statement_mutations_impl(body, false);
                if body_info.contains_destructive_mutation {
                    mutations.contains_destructive_mutation = true;
                    if mutations.destructive_clause.is_none() {
                        mutations.destructive_clause = body_info.destructive_clause;
                    }
                }
            }
        }
    }

    mutations.recognized = recognized;
    mutations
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
        match self {
            Self::CreateClause { .. } => Some("CREATE"),
            Self::MergeClause { .. } => Some("MERGE"),
            Self::SetClause { .. } | Self::SetItem { .. } | Self::SetLabels { .. } => Some("SET"),
            Self::DeleteClause { detach: true, .. } => Some("DETACH DELETE"),
            Self::DeleteClause { detach: false, .. } => Some("DELETE"),
            Self::RemoveClause { .. } => Some("REMOVE"),
            Self::ProcedureCall {
                namespace,
                procedure,
                ..
            } if procedure_is_mutating(namespace.as_deref(), procedure) => Some("CALL"),
            _ => None,
        }
    }

    /// Returns `true` if this AST node represents any graph mutation clause.
    pub fn is_mutation(&self) -> bool {
        self.mutation_clause_name().is_some()
    }

    /// Returns `true` if this AST node represents a destructive mutation (`DELETE`, `DETACH DELETE`, `REMOVE`).
    pub fn is_destructive_mutation(&self) -> bool {
        matches!(self, Self::DeleteClause { .. } | Self::RemoveClause { .. })
            || matches!(
                self,
                Self::ProcedureCall {
                    namespace,
                    procedure,
                    ..
                } if procedure_is_destructive(namespace.as_deref(), procedure)
            )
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
        self.nodes.iter().find_map(AstNode::mutation_clause_name)
    }

    /// Returns the canonical keyword of the first destructive mutation clause in the arena, if any.
    pub fn first_destructive_clause(&self) -> Option<&'static str> {
        self.nodes.iter().find_map(|node| {
            if node.is_destructive_mutation() {
                return node.mutation_clause_name();
            }
            if let AstNode::SetItem {
                target,
                value,
                is_merge: false,
            } = node
            {
                let target_node = self.get(*target).ok();
                let value_node = self.get(*value).ok();
                let erases_property = matches!(
                    (target_node, value_node),
                    (
                        Some(AstNode::PropertyAccess { .. }),
                        Some(AstNode::Literal(LiteralValue::Null))
                    )
                );
                let replaces_entity = matches!(target_node, Some(AstNode::Identifier(_)));
                if erases_property || replaces_entity {
                    return Some("SET");
                }
            }
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cypher_unicode_escape_decoder_matches_engine_forms() {
        assert_eq!(
            decode_cypher_unicode_escapes(r"RETURN 1 AS a\u0062").as_deref(),
            Some("RETURN 1 AS ab")
        );
        assert_eq!(
            decode_cypher_unicode_escapes(r"RETURN 1 AS a\u0062\u0063").as_deref(),
            Some("RETURN 1 AS abc")
        );
        // A doubled backslash does not start an escape.
        assert_eq!(decode_cypher_unicode_escapes(r"a\\u0044"), None);
        // `\U` and malformed hex are kept as written.
        assert_eq!(decode_cypher_unicode_escapes(r"a\U00000062"), None);
        assert_eq!(decode_cypher_unicode_escapes(r"a\u00ZZ"), None);
        assert_eq!(decode_cypher_unicode_escapes("plain text"), None);
        // A surrogate pair is only paired when the second escape starts with `\u`.
        assert_eq!(
            decode_cypher_unicode_escapes(r"RETURN 'a\uD83D\uDE00'").as_deref(),
            Some("RETURN 'a\u{1f600}'")
        );
        assert_eq!(
            decode_cypher_unicode_escapes(r"\uD800\uDC00").as_deref(),
            Some("\u{10000}")
        );
        assert_eq!(decode_cypher_unicode_escapes(r"\uD800xxDC00"), None);
        // A decoding that does not tokenize contributes nothing.
        assert_eq!(decode_cypher_unicode_escapes(r"RETURN '\u0027'"), None);
        assert_eq!(decode_cypher_unicode_escapes(r"RETURN '\u005c'"), None);
    }

    #[test]
    fn escaped_clause_keywords_are_classified_as_their_decoded_clause() {
        for (statement, clause) in [
            (r"MATCH (n:ZzUescOffline) \u0044ELETE n", "DELETE"),
            (
                r"MATCH (n:ZzUescOffline) DETACH \u0044ELETE n",
                "DETACH DELETE",
            ),
            (
                r"MATCH (n:ZzUescOffline) \u0044ETACH \u0044ELETE n",
                "DETACH DELETE",
            ),
            (r"MATCH (n:ZzUescOffline) DELETE \u006E", "DELETE"),
            (r"MATCH (n:zz_uesc_\u004c) DELETE n", "DELETE"),
            (r"MATCH (n:ZzUescOffline) \u0053ET n.p = null", "SET"),
            (r"MATCH (n:ZzUescOffline) SET \u006E.p = null", "SET"),
        ] {
            let info = classify_statement_mutations(statement);
            assert!(info.recognized, "{statement}");
            assert!(info.contains_mutation, "{statement}");
            assert!(info.contains_destructive_mutation, "{statement}");
            assert_eq!(info.destructive_clause, Some(clause), "{statement}");
        }
    }

    #[test]
    fn escaped_read_statements_and_controls_stay_reads() {
        for statement in [
            r"RETURN 1 AS a\u0062",
            r"RETURN 1 AS `a\u0062`",
            r"MATCH (n:ZzUescOffline) RETURN n \u0041S x",
            r"MATCH (n:ZzUescOffline) RETURN \u0027DELETE\u0027 AS x",
            r"MATCH\u0020(n:ZzUescOffline) RETURN n",
            r"MATCH (n:ZzUescCaf\u00e9) RETURN n",
            r"MATCH (n:ZzUescOffline) WHERE n.p = $p RETURN n",
            // Engines reject these spellings, so they are not decoded.
            r"MATCH (n:ZzUescOffline) \U00000044ELETE n",
            r"MATCH (n:ZzUescOffline) \\u0044ELETE n",
            r"MATCH (n:ZzUescOffline) \u00ZZDELETE n",
        ] {
            let info = classify_statement_mutations(statement);
            assert!(info.recognized, "{statement}");
            assert!(!info.contains_mutation, "{statement}");
            assert!(!info.contains_destructive_mutation, "{statement}");
        }
    }

    #[test]
    fn escaped_literal_that_breaks_the_decoded_text_keeps_written_verdict() {
        for statement in [
            r"SELECT '\u0027'",
            r"SELECT '\u005c'",
            r"RETURN '\u0027'",
            r"RETURN '\u005c'",
            r#"MATCH (n:ZzUescOffline) WHERE n.p = '{"q":"\u0027"}' RETURN n"#,
            r#"MATCH (n:ZzUescOffline) WHERE n.p = '{"q":"\u005c"}' RETURN n"#,
        ] {
            let info = classify_statement_mutations(statement);
            assert!(info.recognized, "{statement}");
            assert!(!info.contains_mutation, "{statement}");
            assert!(!info.contains_destructive_mutation, "{statement}");
            assert!(!classify_statement_governance(statement).contains_destructive_mutation);
        }
        for statement in [r"RETURN '\u0027'", r"RETURN '\u005c'"] {
            let cypher =
                classify_statement_governance_for_syntax(statement, GovernanceSyntax::Cypher);
            assert!(cypher.recognized, "{statement}");
            assert!(!cypher.contains_mutation, "{statement}");
        }
    }

    #[test]
    fn decoded_literal_boundary_forms_keep_their_written_verdict() {
        for statement in [
            "SELECT '''",
            r"SELECT '\'",
            "RETURN '''",
            r"RETURN '\'",
            r#"MATCH (n:ZzUescOffline) WHERE n.p = '{"q":"'"}' RETURN n"#,
        ] {
            let info = classify_statement_mutations(statement);
            assert!(!info.recognized, "{statement}");
            assert!(!info.contains_mutation, "{statement}");
            assert!(!info.contains_destructive_mutation, "{statement}");
        }
    }

    #[test]
    fn escaped_readings_that_form_mutating_text_stay_strict() {
        for (statement, clause) in [
            (r"RETURN 'a' DETACH DELETE n RETURN 'b'", "DETACH DELETE"),
            (r"SELECT 1 -- \u0044ROP TABLE t", "DROP"),
        ] {
            let info = classify_statement_mutations(statement);
            assert!(info.recognized, "{statement}");
            assert!(info.contains_destructive_mutation, "{statement}");
            assert_eq!(info.destructive_clause, Some(clause), "{statement}");
        }
    }

    #[test]
    fn escaped_clause_keywords_are_destructive_in_cypher_governance() {
        for statement in [
            r"MATCH (n:ZzUescOffline) \u0044ELETE n",
            r"MATCH (n:ZzUescOffline) DETACH \u0044ELETE n",
            r"MATCH (n:ZzUescOffline) \u0053ET n.p = null",
        ] {
            let info =
                classify_statement_governance_for_syntax(statement, GovernanceSyntax::Cypher);
            assert!(info.recognized, "{statement}");
            assert!(info.contains_mutation, "{statement}");
            assert!(info.contains_destructive_mutation, "{statement}");
            let unknown = classify_statement_governance(statement);
            assert!(unknown.contains_destructive_mutation, "{statement}");
        }
        let read = classify_statement_governance_for_syntax(
            r"MATCH (n:ZzUescOffline) RETURN n \u0041S x",
            GovernanceSyntax::Cypher,
        );
        assert!(read.recognized);
        assert!(!read.contains_mutation);
    }

    #[test]
    fn sql_governance_does_not_decode_cypher_unicode_escapes() {
        let literal = classify_statement_governance_for_syntax(
            r"SELECT '\u0044ELETE'",
            GovernanceSyntax::Sql,
        );
        assert!(literal.recognized);
        assert!(!literal.contains_destructive_mutation);
        let opaque_body = classify_statement_governance_for_syntax(
            r"DO $$ \u0044ELETE zz_uesc_t $$",
            GovernanceSyntax::Sql,
        );
        assert!(!opaque_body.contains_destructive_mutation);
    }

    #[test]
    fn dialect_agnostic_reading_decodes_sql_text_with_an_escaped_clause_keyword() {
        // A SQL engine does not decode these escapes, so this is a stricter
        // verdict on text that reads as a SELECT. It is accepted because the
        // text spells a clause keyword with an escape.
        for statement in [
            r"SELECT $$ \u0044ELETE $$",
            r"DO $$ \u0044ELETE zz_uesc_t $$",
            r"SELECT * FROM ag_catalog.cypher('g', $$ MATCH (n) \u0044ELETE n $$) AS (v agtype)",
        ] {
            let info = classify_statement_mutations(statement);
            assert!(
                info.contains_destructive_mutation,
                "{statement} must be destructive after the decoded Cypher reading"
            );
        }
    }

    #[test]
    fn decoded_reading_adds_flags_through_every_odd_decoded_form() {
        // A decoded form that is not recognized, or that keeps a SQL
        // dollar-quoted span, still contributes the flags it detected. Each
        // statement is destructive on the decoded reading and the written
        // reading stays recognized.
        let comment_pair = "MATCH (n:ZzUescOffline) // $q$ note $q$\n\\u0044ELETE n";
        let backtick_pair = "MATCH (n:ZzUescOffline) WHERE n.`$q$ $q$` = 1 \\u0044ELETE n";
        for statement in [
            r"MATCH (n:ZzUescOffline) WITH n, 1 AS a\u200bb \u0044ELETE n",
            r"MATCH (n:ZzUescOffline) WITH n, 1 AS a\u034fb \u0044ELETE n",
            r"MATCH (n:ZzUescOffline) WITH n, 1 AS a\ufe0fb \u0044ELETE n",
            r"MATCH (n:ZzUescOffline) WITH n, 1 AS a\uDB40\uDD00b \u0044ELETE n",
            comment_pair,
            backtick_pair,
        ] {
            let info = classify_statement_mutations(statement);
            assert!(info.recognized, "{statement}");
            assert!(info.contains_mutation, "{statement}");
            assert!(info.contains_destructive_mutation, "{statement}");
            assert_eq!(info.destructive_clause, Some("DELETE"), "{statement}");
            let governance = classify_statement_governance(statement);
            assert!(
                governance.contains_destructive_mutation,
                "{statement} must be destructive in governance"
            );
        }
    }

    #[test]
    fn r1_controls_keep_their_written_verdict_after_unconditional_merge() {
        // Literal escapes that decode to `'` or `\` do not tokenize, so no
        // decoded reading exists and the written verdict is unchanged.
        for statement in [
            r"SELECT '\u0027'",
            r"SELECT '\u005c'",
            r"RETURN '\u0027'",
            r"RETURN '\u005c'",
            r#"MATCH (n:ZzUescOffline) WHERE n.p = '{"q":"\u0027"}' RETURN n"#,
            r#"MATCH (n:ZzUescOffline) WHERE n.p = '{"q":"\u005c"}' RETURN n"#,
        ] {
            let info = classify_statement_mutations(statement);
            assert!(info.recognized, "{statement}");
            assert!(!info.contains_mutation, "{statement}");
            assert!(!info.contains_destructive_mutation, "{statement}");
            let governance = classify_statement_governance(statement);
            assert!(governance.recognized, "{statement}");
            assert!(!governance.contains_mutation, "{statement}");
            assert!(!governance.contains_destructive_mutation, "{statement}");
        }
        // The written forms stay unrecognized exactly as before.
        for statement in ["SELECT '''", r"SELECT '\'", "RETURN '''", r"RETURN '\'"] {
            let info = classify_statement_mutations(statement);
            assert!(!info.recognized, "{statement}");
            assert!(!info.contains_mutation, "{statement}");
            assert!(!info.contains_destructive_mutation, "{statement}");
        }
    }

    #[test]
    fn governance_recursion_depth_limit_fails_closed() {
        let at_limit = classify_statement_governance_for_dialect(
            "MATCH (n) RETURN n",
            DialectConfig::CYPHER_AGE_BODY,
            false,
            MAX_GOVERNANCE_DEPTH,
        );
        assert!(at_limit.recognized);

        let over_limit = classify_statement_governance_for_dialect(
            "MATCH (n) RETURN n",
            DialectConfig::CYPHER_AGE_BODY,
            false,
            MAX_GOVERNANCE_DEPTH + 1,
        );
        assert!(!over_limit.recognized);
        assert!(!over_limit.contains_mutation);
        assert!(!over_limit.contains_destructive_mutation);
    }

    #[test]
    fn default_ignorable_table_is_sorted_disjoint_and_complete() {
        assert!(!DEFAULT_IGNORABLE_RANGES.is_empty());
        for pair in DEFAULT_IGNORABLE_RANGES {
            assert!(pair.0 <= pair.1, "inverted range: {pair:?}");
        }
        for win in DEFAULT_IGNORABLE_RANGES.windows(2) {
            let (_, prev_end) = win[0];
            let (next_start, _) = win[1];
            assert!(
                u32::from(prev_end) + 1 < u32::from(next_start),
                "ranges must be strictly sorted, disjoint, and merged: {:?} vs {:?}",
                win[0],
                win[1]
            );
        }

        let raw_table = include_str!("../tests/data/unicode_17_0_0_default_ignorable.txt");
        let mut expected_ranges: Vec<(u32, u32)> = Vec::new();
        for line in raw_table.lines() {
            let trimmed = line.split('#').next().unwrap_or("").trim();
            if trimmed.is_empty() {
                continue;
            }
            let range_part = trimmed.split(';').next().expect("range column").trim();
            let (start, end) = match range_part.split_once("..") {
                Some((s, e)) => (
                    u32::from_str_radix(s.trim(), 16).expect("hex start"),
                    u32::from_str_radix(e.trim(), 16).expect("hex end"),
                ),
                None => {
                    let cp = u32::from_str_radix(range_part, 16).expect("hex code point");
                    (cp, cp)
                }
            };
            if let Some(prev) = expected_ranges.last_mut()
                && prev.1 + 1 == start
            {
                prev.1 = end;
            } else {
                expected_ranges.push((start, end));
            }
        }
        assert_eq!(DEFAULT_IGNORABLE_RANGES.len(), expected_ranges.len());
        for (&(start_ch, end_ch), &(req_start, req_end)) in
            DEFAULT_IGNORABLE_RANGES.iter().zip(&expected_ranges)
        {
            assert_eq!(u32::from(start_ch), req_start);
            assert_eq!(u32::from(end_ch), req_end);
        }

        // Sweep every Unicode scalar value and verify `is_default_ignorable` (and
        // `is_unicode_ident_char` on `XID_Continue`) against the independent raw table.
        let in_expected = |cp: u32| -> bool {
            expected_ranges
                .binary_search_by(|&(s, e)| {
                    if cp < s {
                        std::cmp::Ordering::Greater
                    } else if cp > e {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .is_ok()
        };
        let mut xid_di_count = 0usize;
        for cp in 0..=0x10_FFFFu32 {
            let Some(ch) = char::from_u32(cp) else {
                continue;
            };
            let expected_di = in_expected(cp);
            assert_eq!(
                is_default_ignorable(ch),
                expected_di,
                "Default_Ignorable mismatch at U+{cp:04X}"
            );
            if unicode_ident::is_xid_continue(ch) {
                assert_eq!(
                    is_unicode_ident_char(ch),
                    !expected_di,
                    "XID_Continue acceptance mismatch at U+{cp:04X}"
                );
                if expected_di {
                    xid_di_count += 1;
                }
            }
        }
        assert_eq!(xid_di_count, 269);
    }

    #[test]
    fn unicode_ident_char_boundary_code_points() {
        for accepted in ['a', 'Z', '0', '_', 'é', '\u{0301}', '\u{00B7}', '名'] {
            assert!(
                unicode_ident::is_xid_continue(accepted) && is_unicode_ident_char(accepted),
                "expected U+{:04X} ({accepted:?}) to be accepted",
                u32::from(accepted)
            );
        }
        for non_xid in ['\u{00A0}', '\u{00A9}', '\u{00B2}', '\u{1F600}'] {
            assert!(
                !unicode_ident::is_xid_continue(non_xid) && !is_unicode_ident_char(non_xid),
                "expected U+{:04X} ({non_xid:?}) to be rejected outside XID_Continue",
                u32::from(non_xid)
            );
        }
        for xid_but_ignorable in [
            '\u{034F}',
            '\u{115F}',
            '\u{1160}',
            '\u{17B4}',
            '\u{17B5}',
            '\u{180B}',
            '\u{180D}',
            '\u{180F}',
            '\u{200C}',
            '\u{200D}',
            '\u{3164}',
            '\u{FE00}',
            '\u{FE0F}',
            '\u{FFA0}',
            '\u{E0100}',
            '\u{E01EF}',
        ] {
            assert!(
                unicode_ident::is_xid_continue(xid_but_ignorable),
                "expected U+{:04X} to be in XID_Continue",
                u32::from(xid_but_ignorable)
            );
            assert!(
                !is_unicode_ident_char(xid_but_ignorable),
                "expected U+{:04X} (Default_Ignorable) to be rejected",
                u32::from(xid_but_ignorable)
            );
        }
    }
}
