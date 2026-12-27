//! Typed query parameter values preserved from callers into each native database driver.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

pub use crate::value::{
    format_datetime_iso, format_iso_date, format_iso_duration, format_iso_time, parse_decimal_f64,
};

/// Timezone attachment for a [`ParamValue::DateTime`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ParamTimezone {
    /// Fixed offset from UTC in seconds (for example `+02:00` -> `7200`, `UTC` -> `0`).
    OffsetSeconds(i32),
    /// Named IANA timezone together with its resolved UTC offset at the represented instant.
    ZoneId {
        /// IANA timezone identifier (for example `"Europe/Berlin"`).
        id: String,
        /// Resolved UTC offset in seconds at the represented instant.
        offset_seconds: i32,
    },
}

impl ParamTimezone {
    /// Returns the UTC offset in seconds at the represented instant.
    pub fn offset_seconds(&self) -> i32 {
        match self {
            Self::OffsetSeconds(off) => *off,
            Self::ZoneId { offset_seconds, .. } => *offset_seconds,
        }
    }
}

/// Typed query parameter value preserving temporal, binary, UUID, and decimal types
/// across the FFI boundary and into every native database driver.
///
/// Genuine strings stay `ParamValue::Json(serde_json::Value::String(_))` and are never
/// reinterpreted as dates, UUIDs, or numbers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ParamValue {
    /// Plain JSON scalar or container value (`null`, `bool`, `int`/`float`, `str`, JSON list/map).
    Json(serde_json::Value),
    /// Explicit JSON value (`voyager_ogm.Json(...)`): PostgreSQL binds it as `jsonb`
    /// regardless of the parameter's SQL context, and other drivers pass the inner
    /// value through unchanged.
    Jsonb(Box<ParamValue>),
    /// 64-bit IEEE-754 floating-point value (including `NaN`, `Infinity`, `-Infinity`).
    Float(f64),
    /// Raw binary byte buffer (`bytes` / `bytearray`).
    Bytes(Vec<u8>),
    /// Calendar date without time or timezone (`datetime.date`).
    Date {
        /// Calendar year (proleptic Gregorian).
        year: i32,
        /// Month of year (`1..=12`).
        month: u8,
        /// Day of month (`1..=31`).
        day: u8,
    },
    /// Wall-clock time of day (`datetime.time`), optionally with a fixed UTC offset.
    Time {
        /// Hour of day (`0..=23`).
        hour: u8,
        /// Minute of hour (`0..=59`).
        minute: u8,
        /// Second of minute (`0..=59`, or `60` for leap seconds).
        second: u8,
        /// Sub-second nanoseconds (`0..=999_999_999`).
        nanosecond: u32,
        /// Optional fixed UTC offset in seconds (`Some` -> offset time, `None` -> local time).
        tz_offset_seconds: Option<i32>,
    },
    /// Naive date and time without timezone (`datetime.datetime` with `tzinfo = None`).
    LocalDateTime {
        /// Calendar year.
        year: i32,
        /// Month of year (`1..=12`).
        month: u8,
        /// Day of month (`1..=31`).
        day: u8,
        /// Hour of day (`0..=23`).
        hour: u8,
        /// Minute of hour (`0..=59`).
        minute: u8,
        /// Second of minute (`0..=59`, or `60` for leap seconds).
        second: u8,
        /// Sub-second nanoseconds (`0..=999_999_999`).
        nanosecond: u32,
    },
    /// Timezone-aware date and time (`datetime.datetime` with `tzinfo != None`).
    DateTime {
        /// Seconds since Unix epoch (`1970-01-01T00:00:00Z`).
        utc_seconds: i64,
        /// Sub-second nanoseconds (`0..=999_999_999`).
        nanosecond: u32,
        /// Attached fixed UTC offset or named IANA timezone.
        tz: ParamTimezone,
    },
    /// Calendar/clock duration (`datetime.timedelta`).
    Duration {
        /// Calendar months (`0` for Python `timedelta`).
        months: i64,
        /// Signed days component.
        days: i64,
        /// Seconds component.
        seconds: i64,
        /// Sub-second nanoseconds component.
        nanoseconds: i64,
    },
    /// Canonical lowercase hyphenated UUID string (`uuid.UUID`).
    Uuid(String),
    /// Exact decimal text representation (`decimal.Decimal`).
    Decimal(String),
    /// 2D spatial point (`srid`, `x`, `y`).
    Point2D {
        /// Spatial reference system identifier.
        srid: i64,
        /// X coordinate (longitude for geographic points).
        x: f64,
        /// Y coordinate (latitude for geographic points).
        y: f64,
    },
    /// 3D spatial point (`srid`, `x`, `y`, `z`).
    Point3D {
        /// Spatial reference system identifier.
        srid: i64,
        /// X coordinate (longitude for geographic points).
        x: f64,
        /// Y coordinate (latitude for geographic points).
        y: f64,
        /// Z coordinate (height for geographic points).
        z: f64,
    },
    /// Ordered list of typed parameter values.
    List(Vec<ParamValue>),
    /// Key-value map of typed parameter values.
    Map(HashMap<String, ParamValue>),
}

impl ParamValue {
    /// Returns a `serde_json::Value` representation for JSON-only targets (such as Apache AGE `cypher()` maps).
    pub fn to_json_value(&self) -> serde_json::Value {
        match self {
            Self::Json(v) => v.clone(),
            Self::Jsonb(inner) => inner.to_json_value(),
            Self::Float(f) => serde_json::Number::from_f64(*f)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null),
            Self::Bytes(b) => serde_json::Value::Array(
                b.iter()
                    .map(|byte| serde_json::Value::Number((*byte).into()))
                    .collect(),
            ),
            Self::Date { year, month, day } => {
                serde_json::Value::String(format_iso_date(*year, *month, *day))
            }
            Self::Time {
                hour,
                minute,
                second,
                nanosecond,
                tz_offset_seconds,
            } => serde_json::Value::String(format_iso_time(
                *hour,
                *minute,
                *second,
                *nanosecond,
                *tz_offset_seconds,
            )),
            Self::LocalDateTime {
                year,
                month,
                day,
                hour,
                minute,
                second,
                nanosecond,
            } => serde_json::Value::String(format!(
                "{}T{}",
                format_iso_date(*year, *month, *day),
                format_iso_time(*hour, *minute, *second, *nanosecond, None)
            )),
            Self::DateTime {
                utc_seconds,
                nanosecond,
                tz,
            } => serde_json::Value::String(format_datetime_iso(
                *utc_seconds,
                *nanosecond,
                Some(tz.offset_seconds()),
            )),
            Self::Duration {
                months,
                days,
                seconds,
                nanoseconds,
            } => serde_json::Value::String(format_iso_duration(
                *months,
                *days,
                *seconds,
                *nanoseconds,
            )),
            Self::Uuid(s) => serde_json::Value::String(s.clone()),
            Self::Decimal(s) => {
                if let Some(f) = parse_decimal_f64(s)
                    && let Some(n) = serde_json::Number::from_f64(f)
                {
                    return serde_json::Value::Number(n);
                }
                serde_json::Value::Null
            }
            Self::Point2D { srid, x, y } => {
                let mut obj = serde_json::Map::with_capacity(3);
                obj.insert(
                    "srid".to_string(),
                    serde_json::Value::Number((*srid).into()),
                );
                obj.insert(
                    "x".to_string(),
                    serde_json::Number::from_f64(*x)
                        .map(serde_json::Value::Number)
                        .unwrap_or(serde_json::Value::Null),
                );
                obj.insert(
                    "y".to_string(),
                    serde_json::Number::from_f64(*y)
                        .map(serde_json::Value::Number)
                        .unwrap_or(serde_json::Value::Null),
                );
                serde_json::Value::Object(obj)
            }
            Self::Point3D { srid, x, y, z } => {
                let mut obj = serde_json::Map::with_capacity(4);
                obj.insert(
                    "srid".to_string(),
                    serde_json::Value::Number((*srid).into()),
                );
                obj.insert(
                    "x".to_string(),
                    serde_json::Number::from_f64(*x)
                        .map(serde_json::Value::Number)
                        .unwrap_or(serde_json::Value::Null),
                );
                obj.insert(
                    "y".to_string(),
                    serde_json::Number::from_f64(*y)
                        .map(serde_json::Value::Number)
                        .unwrap_or(serde_json::Value::Null),
                );
                obj.insert(
                    "z".to_string(),
                    serde_json::Number::from_f64(*z)
                        .map(serde_json::Value::Number)
                        .unwrap_or(serde_json::Value::Null),
                );
                serde_json::Value::Object(obj)
            }
            Self::List(items) => {
                serde_json::Value::Array(items.iter().map(Self::to_json_value).collect())
            }
            Self::Map(map) => {
                let sorted: BTreeMap<&str, &ParamValue> =
                    map.iter().map(|(k, v)| (k.as_str(), v)).collect();
                let mut obj = serde_json::Map::with_capacity(sorted.len());
                for (k, v) in sorted {
                    obj.insert(k.to_string(), v.to_json_value());
                }
                serde_json::Value::Object(obj)
            }
        }
    }
}

impl From<serde_json::Value> for ParamValue {
    fn from(v: serde_json::Value) -> Self {
        Self::Json(v)
    }
}

impl From<&serde_json::Value> for ParamValue {
    fn from(v: &serde_json::Value) -> Self {
        Self::Json(v.clone())
    }
}

impl From<bool> for ParamValue {
    fn from(b: bool) -> Self {
        Self::Json(serde_json::Value::Bool(b))
    }
}

impl From<i64> for ParamValue {
    fn from(i: i64) -> Self {
        Self::Json(serde_json::Value::Number(i.into()))
    }
}

impl From<i32> for ParamValue {
    fn from(i: i32) -> Self {
        Self::Json(serde_json::Value::Number(i.into()))
    }
}

impl From<f64> for ParamValue {
    fn from(f: f64) -> Self {
        match serde_json::Number::from_f64(f) {
            Some(n) => Self::Json(serde_json::Value::Number(n)),
            None => Self::Float(f),
        }
    }
}

impl From<String> for ParamValue {
    fn from(s: String) -> Self {
        Self::Json(serde_json::Value::String(s))
    }
}

impl From<&str> for ParamValue {
    fn from(s: &str) -> Self {
        Self::Json(serde_json::Value::String(s.to_string()))
    }
}

impl From<Vec<u8>> for ParamValue {
    fn from(b: Vec<u8>) -> Self {
        Self::Bytes(b)
    }
}

const MAX_LITERAL_PARAM_DEPTH: usize = 256;

/// Converts a typed spatial literal into the openCypher `point({...})` map that
/// every Bolt driver understands, keeping the parameter JSON-safe.
fn point_literal_to_param(srid: u32, x: f64, y: f64, z: Option<f64>) -> ParamValue {
    let mut map = HashMap::with_capacity(4);
    if matches!(srid, 4326 | 4979) {
        map.insert("latitude".to_string(), ParamValue::from(y));
        map.insert("longitude".to_string(), ParamValue::from(x));
        if let Some(z) = z {
            map.insert("height".to_string(), ParamValue::from(z));
        }
    } else {
        map.insert("x".to_string(), ParamValue::from(x));
        map.insert("y".to_string(), ParamValue::from(y));
        if let Some(z) = z {
            map.insert("z".to_string(), ParamValue::from(z));
        }
    }
    ParamValue::Map(map)
}

fn literal_to_param_depth(
    value: &voyager_ogm::LiteralValue,
    depth: usize,
) -> crate::error::Result<ParamValue> {
    if depth > MAX_LITERAL_PARAM_DEPTH {
        return Err(crate::error::NetError::CoreError(
            voyager_ogm::Error::InvalidClause(format!(
                "Maximum literal parameter nesting depth exceeded ({MAX_LITERAL_PARAM_DEPTH})"
            )),
        ));
    }

    match value {
        voyager_ogm::LiteralValue::Null => Ok(ParamValue::Json(serde_json::Value::Null)),
        voyager_ogm::LiteralValue::Bool(b) => Ok(ParamValue::from(*b)),
        voyager_ogm::LiteralValue::Int64(i) => Ok(ParamValue::from(*i)),
        voyager_ogm::LiteralValue::Float64(f) => Ok(ParamValue::from(*f)),
        voyager_ogm::LiteralValue::String(s) => Ok(ParamValue::from(s.as_str())),
        voyager_ogm::LiteralValue::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(literal_to_param_depth(item, depth + 1)?);
            }
            Ok(ParamValue::List(out))
        }
        voyager_ogm::LiteralValue::Map(entries) => {
            let mut map = HashMap::with_capacity(entries.len());
            for (k, v) in entries {
                map.insert(k.clone(), literal_to_param_depth(v, depth + 1)?);
            }
            Ok(ParamValue::Map(map))
        }
        voyager_ogm::LiteralValue::Date(value)
        | voyager_ogm::LiteralValue::DateTime(value)
        | voyager_ogm::LiteralValue::LocalDateTime(value)
        | voyager_ogm::LiteralValue::Time(value)
        | voyager_ogm::LiteralValue::LocalTime(value)
        | voyager_ogm::LiteralValue::Duration(value) => Ok(ParamValue::from(value.as_str())),
        voyager_ogm::LiteralValue::Point2D { srid, x, y } => {
            Ok(point_literal_to_param(*srid, *x, *y, None))
        }
        voyager_ogm::LiteralValue::Point3D { srid, x, y, z } => {
            Ok(point_literal_to_param(*srid, *x, *y, Some(*z)))
        }
        voyager_ogm::LiteralValue::ParameterRef(name) => Err(crate::error::NetError::CoreError(
            voyager_ogm::Error::UnsupportedFeature {
                dialect: "driver_params".to_string(),
                feature: format!(
                    "unresolved parameter reference '{name}' cannot be bound as a concrete driver parameter value"
                ),
            },
        )),
        _ => Err(crate::error::NetError::CoreError(
            voyager_ogm::Error::UnsupportedFeature {
                dialect: "driver_params".to_string(),
                feature: "unsupported literal parameter value".to_string(),
            },
        )),
    }
}

impl TryFrom<&voyager_ogm::LiteralValue> for ParamValue {
    type Error = crate::error::NetError;

    fn try_from(value: &voyager_ogm::LiteralValue) -> crate::error::Result<Self> {
        literal_to_param_depth(value, 0)
    }
}

impl TryFrom<voyager_ogm::LiteralValue> for ParamValue {
    type Error = crate::error::NetError;

    fn try_from(value: voyager_ogm::LiteralValue) -> crate::error::Result<Self> {
        Self::try_from(&value)
    }
}

/// Converts a map of compiled AST [`voyager_ogm::LiteralValue`] parameters into driver
/// [`ParamValue`] parameters.
pub fn literal_map_to_driver_params(
    parameters: &HashMap<String, voyager_ogm::LiteralValue>,
) -> crate::error::Result<HashMap<String, ParamValue>> {
    let mut out = HashMap::with_capacity(parameters.len());
    for (name, value) in parameters {
        out.insert(name.clone(), ParamValue::try_from(value)?);
    }
    Ok(out)
}

/// Converts [`voyager_ogm::CompiledQuery::parameters`] into driver [`ParamValue`] parameters.
pub fn compiled_query_params(
    compiled: &voyager_ogm::CompiledQuery,
) -> crate::error::Result<HashMap<String, ParamValue>> {
    literal_map_to_driver_params(&compiled.parameters)
}

/// Extension trait adding [`CompiledQueryDriverExt::driver_params`] onto
/// [`voyager_ogm::CompiledQuery`].
pub trait CompiledQueryDriverExt {
    /// Converts compiled literal parameters into native driver [`ParamValue`] entries.
    fn driver_params(&self) -> crate::error::Result<HashMap<String, ParamValue>>;
}

impl CompiledQueryDriverExt for voyager_ogm::CompiledQuery {
    fn driver_params(&self) -> crate::error::Result<HashMap<String, ParamValue>> {
        compiled_query_params(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use voyager_ogm::{CompiledQuery, ErrorCode, LiteralValue};

    #[test]
    fn converts_every_supported_literal_variant() {
        assert_eq!(
            ParamValue::try_from(&LiteralValue::Null).unwrap(),
            ParamValue::Json(serde_json::Value::Null)
        );
        assert_eq!(
            ParamValue::try_from(&LiteralValue::Bool(true)).unwrap(),
            ParamValue::Json(serde_json::Value::Bool(true))
        );
        assert_eq!(
            ParamValue::try_from(&LiteralValue::Int64(-42)).unwrap(),
            ParamValue::from(-42i64)
        );
        assert_eq!(
            ParamValue::try_from(&LiteralValue::Float64(3.5)).unwrap(),
            ParamValue::from(3.5f64)
        );
        assert!(matches!(
            ParamValue::try_from(&LiteralValue::Float64(f64::NAN)).unwrap(),
            ParamValue::Float(f) if f.is_nan()
        ));
        assert_eq!(
            ParamValue::try_from(&LiteralValue::Float64(f64::INFINITY)).unwrap(),
            ParamValue::Float(f64::INFINITY)
        );
        assert_eq!(
            ParamValue::try_from(&LiteralValue::String("2026-12-03T10:15:30Z".into())).unwrap(),
            ParamValue::from("2026-12-03T10:15:30Z")
        );

        let list = LiteralValue::List(vec![
            LiteralValue::Int64(1),
            LiteralValue::String("a".into()),
            LiteralValue::Bool(false),
            LiteralValue::Null,
        ]);
        assert_eq!(
            ParamValue::try_from(&list).unwrap(),
            ParamValue::List(vec![
                ParamValue::from(1i64),
                ParamValue::from("a"),
                ParamValue::from(false),
                ParamValue::Json(serde_json::Value::Null),
            ])
        );

        let point_map = LiteralValue::Map(vec![
            ("srid".into(), LiteralValue::Int64(4326)),
            ("x".into(), LiteralValue::Float64(-122.4194)),
            ("y".into(), LiteralValue::Float64(37.7749)),
        ]);
        assert_eq!(
            ParamValue::try_from(point_map).unwrap(),
            ParamValue::Map(HashMap::from([
                ("srid".to_string(), ParamValue::from(4326i64)),
                ("x".to_string(), ParamValue::from(-122.4194)),
                ("y".to_string(), ParamValue::from(37.7749)),
            ]))
        );
    }

    #[test]
    fn rejects_parameter_ref_with_coded_error() {
        let err = ParamValue::try_from(&LiteralValue::ParameterRef("$p0".into()))
            .expect_err("ParameterRef is not a bindable value");
        assert_eq!(err.code(), ErrorCode::UnsupportedFeature);
        assert!(err.to_string().contains("$p0"), "{err}");

        let nested = LiteralValue::List(vec![LiteralValue::ParameterRef("$x".into())]);
        let nested_err = ParamValue::try_from(&nested).expect_err("nested ParameterRef fails");
        assert_eq!(nested_err.code(), ErrorCode::UnsupportedFeature);
    }

    #[test]
    fn compiled_query_driver_params_converts_map() {
        let compiled = CompiledQuery::new(
            "MATCH (p:Person {name: $p0}) RETURN p".into(),
            HashMap::from([
                ("p0".to_string(), LiteralValue::String("Alice".into())),
                ("p1".to_string(), LiteralValue::Int64(30)),
            ]),
        );
        let params = compiled.driver_params().unwrap();
        assert_eq!(params.get("p0"), Some(&ParamValue::from("Alice")));
        assert_eq!(params.get("p1"), Some(&ParamValue::from(30i64)));
        assert_eq!(compiled_query_params(&compiled).unwrap(), params);
    }
}
