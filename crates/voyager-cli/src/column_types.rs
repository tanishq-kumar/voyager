//! Per-column datatype inference shared by the interactive shell and `exec` JSON.

use voyager_drivers::ResultValue;
use voyager_drivers::value::ColumnHint;
use voyager_drivers::value::arrow::EmptyColumnKind;

/// Column datatype label shown in the interactive datatype row and `exec` JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ColumnType {
    Int,
    Float,
    Decimal,
    Bool,
    Str,
    Date,
    Time,
    LocalTime,
    DateTime,
    LocalDateTime,
    Duration,
    Point,
    Bytes,
    List(Option<Box<ColumnType>>),
    Map,
    Node,
    Relationship,
    Path,
    Uuid,
    Json,
    Other(String),
    Mixed(Vec<ColumnType>),
    Unknown,
}

impl ColumnType {
    /// Derives the datatype of one non-null result value.
    pub(crate) fn from_value(value: &ResultValue) -> Option<Self> {
        Some(match value {
            ResultValue::Null => return None,
            ResultValue::Bool(_) => Self::Bool,
            ResultValue::Int(_) => Self::Int,
            ResultValue::Float(_) => Self::Float,
            ResultValue::Bytes(_) => Self::Bytes,
            ResultValue::Str(_) => Self::Str,
            ResultValue::Decimal(_) => Self::Decimal,
            ResultValue::Uuid(_) => Self::Uuid,
            ResultValue::Json(_) => Self::Json,
            ResultValue::Date(_) => Self::Date,
            ResultValue::LocalTime(_) => Self::LocalTime,
            ResultValue::Time { .. } => Self::Time,
            ResultValue::LocalDateTime { .. } => Self::LocalDateTime,
            ResultValue::DateTime(_) => Self::DateTime,
            ResultValue::Duration(_) => Self::Duration,
            ResultValue::Point2D(_) | ResultValue::Point3D(_) => Self::Point,
            ResultValue::List(items) => Self::List(Self::list_element_type(items)),
            ResultValue::Map(_) => Self::Map,
            ResultValue::Node(_) => Self::Node,
            ResultValue::Relationship(_) => Self::Relationship,
            ResultValue::Path(_) => Self::Path,
            ResultValue::Structure(_) => Self::Other("struct".to_string()),
            ResultValue::TypedText(text) => Self::from_meta_type(Some(text.meta_type))
                .unwrap_or_else(|| Self::Other(text.meta_type.to_string())),
            _ => Self::Unknown,
        })
    }

    fn list_element_type(items: &[ResultValue]) -> Option<Box<ColumnType>> {
        let mut element: Option<ColumnType> = None;
        for item in items {
            let Some(kind) = ColumnType::from_value(item) else {
                continue;
            };
            match &element {
                None => element = Some(kind),
                Some(existing) if *existing == kind => {}
                Some(_) => return None,
            }
        }
        element.map(Box::new)
    }

    fn from_empty_kind(kind: EmptyColumnKind) -> Self {
        match kind {
            EmptyColumnKind::Bool => Self::Bool,
            EmptyColumnKind::Int => Self::Int,
            EmptyColumnKind::Float => Self::Float,
            EmptyColumnKind::Bytes => Self::Bytes,
            EmptyColumnKind::Str => Self::Str,
            EmptyColumnKind::Uuid => Self::Uuid,
            EmptyColumnKind::Date => Self::Date,
            EmptyColumnKind::TimeUs => Self::LocalTime,
            EmptyColumnKind::TimeTz => Self::Time,
            EmptyColumnKind::TimestampUs => Self::LocalDateTime,
            EmptyColumnKind::TimestampTzUtc => Self::DateTime,
            EmptyColumnKind::DurationUs => Self::Duration,
            EmptyColumnKind::Json => Self::Json,
            _ => Self::Unknown,
        }
    }

    fn from_meta_type(meta_type: Option<&str>) -> Option<Self> {
        match meta_type {
            Some("date") => Some(Self::Date),
            Some("time") => Some(Self::LocalTime),
            Some("time_tz") => Some(Self::Time),
            Some("local_datetime") => Some(Self::LocalDateTime),
            Some("datetime_tz") => Some(Self::DateTime),
            Some("duration") => Some(Self::Duration),
            Some("decimal") => Some(Self::Decimal),
            Some("uuid") => Some(Self::Uuid),
            Some("point") => Some(Self::Point),
            Some("json") => Some(Self::Json),
            Some(other) => Some(Self::Other(other.to_string())),
            None => None,
        }
    }

    /// Maps a protocol column hint to a declared type, or `None` when the value
    /// cells must be inspected to infer the type.
    fn declared(hint: &ColumnHint) -> Option<Self> {
        match hint {
            ColumnHint::Auto | ColumnHint::Age => None,
            ColumnHint::PgDecimal { .. } | ColumnHint::PgDecimalText => Some(Self::Decimal),
            ColumnHint::PgLocalTimeUs => Some(Self::LocalTime),
            ColumnHint::PgUnknownText { type_name } => Some(match type_name {
                Some(name) => Self::Other(name.to_string()),
                None => Self::Str,
            }),
            ColumnHint::PgEmptyTyped(kind) => Some(Self::from_empty_kind(*kind)),
            ColumnHint::PgArray { depth, elem_hint } => {
                let mut kind = match Self::declared(elem_hint) {
                    Some(inner) => Self::List(Some(Box::new(inner))),
                    None => Self::List(None),
                };
                for _ in 1..(*depth).max(1) {
                    kind = Self::List(Some(Box::new(kind)));
                }
                Some(kind)
            }
            ColumnHint::JsonColumn { meta_type } => {
                Some(Self::from_meta_type(*meta_type).unwrap_or(Self::Json))
            }
            ColumnHint::PgMixedArray { meta_type } => Some(match meta_type {
                Some(meta_type) => match Self::from_meta_type(Some(meta_type)) {
                    Some(inner) => Self::List(Some(Box::new(inner))),
                    None => Self::List(None),
                },
                None => Self::List(None),
            }),
            _ => None,
        }
    }

    /// Resolves one column's datatype from a protocol hint or its non-null cells.
    #[cfg(all(test, feature = "shell"))]
    pub(crate) fn for_column(
        hint: Option<&ColumnHint>,
        rows: &[Vec<ResultValue>],
        index: usize,
    ) -> Self {
        let mut state = ColumnState::from_hint(hint);
        for row in rows {
            if let Some(value) = row.get(index) {
                state.observe(value);
            }
        }
        state.resolve()
    }

    /// Full display label for the datatype row and `exec` JSON output.
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Int => "int".to_string(),
            Self::Float => "float".to_string(),
            Self::Decimal => "decimal".to_string(),
            Self::Bool => "bool".to_string(),
            Self::Str => "str".to_string(),
            Self::Date => "date".to_string(),
            Self::Time => "time".to_string(),
            Self::LocalTime => "local_time".to_string(),
            Self::DateTime => "datetime".to_string(),
            Self::LocalDateTime => "local_datetime".to_string(),
            Self::Duration => "duration".to_string(),
            Self::Point => "point".to_string(),
            Self::Bytes => "bytes".to_string(),
            Self::List(None) => "list".to_string(),
            Self::List(Some(element)) => format!("list<{}>", element.label()),
            Self::Map => "map".to_string(),
            Self::Node => "node".to_string(),
            Self::Relationship => "relationship".to_string(),
            Self::Path => "path".to_string(),
            Self::Uuid => "uuid".to_string(),
            Self::Json => "json".to_string(),
            Self::Other(name) => name.clone(),
            Self::Mixed(types) if types.len() == 2 => {
                format!("{}|{}", types[0].label(), types[1].label())
            }
            Self::Mixed(_) => "mixed".to_string(),
            Self::Unknown => "unknown".to_string(),
        }
    }

    /// Abbreviated display label used when a narrow terminal clips the full one.
    #[cfg(feature = "shell")]
    pub(crate) fn abbreviated(&self) -> String {
        match self {
            Self::LocalDateTime => "local_dt".to_string(),
            Self::DateTime => "dt".to_string(),
            Self::LocalTime => "local_t".to_string(),
            Self::Duration => "dur".to_string(),
            Self::Relationship => "rel".to_string(),
            Self::Decimal => "dec".to_string(),
            Self::Point => "pt".to_string(),
            Self::List(Some(element)) => format!("list<{}>", element.abbreviated()),
            Self::Mixed(types) if types.len() == 2 => {
                format!("{}|{}", types[0].abbreviated(), types[1].abbreviated())
            }
            Self::Mixed(_) => "mixed".to_string(),
            Self::Other(name) => match name.as_str() {
                "local_datetime" => "local_dt".to_string(),
                "datetime_tz" => "dt".to_string(),
                "time_tz" => "time".to_string(),
                "duration" => "dur".to_string(),
                "relationship" => "rel".to_string(),
                "decimal" => "dec".to_string(),
                _ => name.clone(),
            },
            other => other.label(),
        }
    }

    #[cfg(feature = "shell")]
    fn is_numeric(&self) -> bool {
        match self {
            Self::Int | Self::Float | Self::Decimal => true,
            Self::Other(name) => matches!(name.as_str(), "int" | "float" | "decimal" | "hugeint"),
            _ => false,
        }
    }

    /// Whether a column with this datatype is right-aligned.
    #[cfg(feature = "shell")]
    pub(crate) fn is_right_aligned(&self) -> bool {
        match self {
            Self::Mixed(types) => !types.is_empty() && types.iter().all(Self::is_numeric),
            other => other.is_numeric(),
        }
    }
}

/// Per-column datatype state accumulated one row at a time.
#[derive(Debug, Clone)]
enum ColumnState {
    Declared(ColumnType),
    Observed {
        is_age: bool,
        types: Vec<ColumnType>,
    },
}

impl ColumnState {
    fn from_hint(hint: Option<&ColumnHint>) -> Self {
        let hint = hint.unwrap_or(&ColumnHint::Auto);
        match ColumnType::declared(hint) {
            Some(declared) => Self::Declared(declared),
            None => Self::Observed {
                is_age: matches!(hint, ColumnHint::Age),
                types: Vec::new(),
            },
        }
    }

    fn observe(&mut self, value: &ResultValue) {
        let Self::Observed { types, .. } = self else {
            return;
        };
        let Some(kind) = ColumnType::from_value(value) else {
            return;
        };
        if !types.contains(&kind) {
            types.push(kind);
        }
    }

    fn resolve(&self) -> ColumnType {
        match self {
            Self::Declared(declared) => declared.clone(),
            Self::Observed { is_age, types } => match types.len() {
                0 if *is_age => ColumnType::Other("agtype".to_string()),
                0 => ColumnType::Unknown,
                1 => types[0].clone(),
                _ => ColumnType::Mixed(types.clone()),
            },
        }
    }
}

/// Incremental datatype inference for streamed result rows, in column order.
#[derive(Debug, Clone)]
pub(crate) struct ColumnTypeTracker {
    states: Vec<ColumnState>,
}

impl ColumnTypeTracker {
    pub(crate) fn new(columns: usize, hints: &[ColumnHint]) -> Self {
        Self {
            states: (0..columns)
                .map(|index| ColumnState::from_hint(hints.get(index)))
                .collect(),
        }
    }

    /// Feeds one emitted row into the per-column state.
    pub(crate) fn observe_row(&mut self, row: &[ResultValue]) {
        for (index, state) in self.states.iter_mut().enumerate() {
            if let Some(value) = row.get(index) {
                state.observe(value);
            }
        }
    }

    pub(crate) fn labels(&self) -> Vec<String> {
        self.states
            .iter()
            .map(|state| state.resolve().label())
            .collect()
    }
}

/// Derives one column type per result column from hints and rows.
#[cfg(feature = "shell")]
pub(crate) fn derive_column_types(
    columns: usize,
    rows: &[Vec<ResultValue>],
    hints: &[ColumnHint],
) -> Vec<ColumnType> {
    let mut tracker = ColumnTypeTracker::new(columns, hints);
    for row in rows {
        tracker.observe_row(row);
    }
    tracker.states.iter().map(ColumnState::resolve).collect()
}
