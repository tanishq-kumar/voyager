use super::*;

const RETURN_SPEC_KEYS: &[&str] = &[
    "spec_version",
    "spec_revision",
    "projections",
    "distinct",
    "order_by",
    "skip",
    "limit",
];

const LEGACY_CLAUSE_KEYS: &[&str] = &[
    "load_csv",
    "unwinds",
    "matches",
    "mutations",
    "with_clauses",
    "linear_clauses",
    "projections",
    "distinct",
    "order_by",
    "skip",
    "limit",
];

const UNION_FORBIDDEN_KEYS: &[&str] = &[
    "load_csv",
    "unwinds",
    "matches",
    "mutations",
    "with_clauses",
    "linear_clauses",
    "projections",
    "distinct",
];

const PIPELINE_ITEM_KEYS: &[&str] = &[
    "load_csv",
    "unwind",
    "match",
    "linear",
    "with",
    "mutation",
    "call",
    "call_subquery",
    "return",
];

pub(super) fn present_value<'a>(dict: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    dict.get(key).filter(|value| !value.is_null())
}

fn apply_load_csv_value(
    builder: &mut QueryBuilder,
    value: &Value,
    path: &SpecPath,
) -> Result<(), SpecError> {
    let array = expect_spec_array(value, path, "load_csv")?;
    check_spec_arity_bounded(array, path, "load_csv", 3, 3, "[url, with_headers, alias]")?;
    let url = extract_string(&array[0], &path.index(0), "a string URL")?;
    let with_headers = extract_bool(&array[1], &path.index(1), "a boolean")?;
    let alias = extract_string(&array[2], &path.index(2), "a string alias")?;
    builder.load_csv(url, with_headers, alias);
    Ok(())
}

fn apply_unwind_entry(
    builder: &mut QueryBuilder,
    entry: &Value,
    depth: usize,
    path: &SpecPath,
    allow_expression: bool,
) -> Result<(), SpecError> {
    let array = expect_spec_array(entry, path, "unwind entry")?;
    check_spec_arity_bounded(
        array,
        path,
        "unwind entry",
        2,
        2,
        "[param_or_expression, alias]",
    )?;
    if let Some(param_name) = array[0].as_str() {
        let param_name = strip_leading_dollar(param_name.to_string());
        if param_name.is_empty() {
            return Err(make_spec_err(
                &path.index(0),
                "Invalid 'unwind entry': the parameter name must be a non-empty string.",
            ));
        }
        check_spec_param_name(&param_name, &path.index(0))?;
        let alias = extract_string(&array[1], &path.index(1), "a string alias")?;
        builder.unwind_param(param_name, alias);
        return Ok(());
    }
    if !allow_expression {
        return Err(expected_error(
            &array[0],
            &path.index(0),
            "a string parameter name",
        ));
    }
    let expression = value_to_node_handle(builder, &array[0], depth, &path.index(0))?;
    let alias = extract_string(&array[1], &path.index(1), "a string alias")?;
    builder.unwind(expression, alias);
    Ok(())
}

fn apply_match_clause(
    builder: &mut QueryBuilder,
    value: &Value,
    depth: usize,
    path: &SpecPath,
) -> Result<bool, SpecError> {
    let Some(m_dict) = value.as_object() else {
        return Err(make_spec_err(
            path,
            format!(
                "expected a match clause object, got {}",
                json_type_name(value)
            ),
        ));
    };
    reject_unknown_keys(m_dict, path, MATCH_SPEC_KEYS, "match clause")?;
    if let Some(m_ver_item) = m_dict.get("spec_version") {
        let version_path = path.key("spec_version");
        let m_ver = extract_u32(m_ver_item, &version_path, "an integer major version number")?;
        if m_ver != SPEC_VERSION {
            return Err(make_spec_err(
                &version_path,
                format!(
                    "Unsupported match clause spec_version: {m_ver}. Supported major versions: {SPEC_VERSION}."
                ),
            ));
        }
    }
    validate_spec_revision(m_dict.get("spec_revision"), path, "The match clause")?;
    let paths_item = m_dict.get("paths").ok_or_else(|| {
        make_spec_err(
            &path.key("paths"),
            "missing required 'paths' in match clause.",
        )
    })?;
    if paths_item.is_null() {
        return Err(make_spec_err(
            &path.key("paths"),
            "missing required 'paths' in match clause.",
        ));
    }
    let paths_path = path.key("paths");
    let paths = expect_spec_array(paths_item, &paths_path, "paths")?;

    let is_optional = if let Some(optional_item) = m_dict.get("optional") {
        if optional_item.is_null() {
            false
        } else {
            extract_bool(optional_item, &path.key("optional"), "a boolean")?
        }
    } else {
        false
    };
    if is_optional {
        builder.optional_match();
    } else {
        builder.r#match();
    }

    if let Some(mode_item) = m_dict.get("path_mode")
        && !mode_item.is_null()
    {
        let mode_path = path.key("path_mode");
        let mode_str = extract_string(mode_item, &mode_path, "a string path mode")?;
        let mode = match mode_str.as_str() {
            "trail" => PathMode::Trail,
            "simple" => PathMode::Simple,
            "acyclic" => PathMode::Acyclic,
            "walk" => PathMode::Walk,
            "none" => PathMode::None,
            other => {
                return Err(make_spec_err(
                    &mode_path,
                    format!(
                        "unknown path_mode '{other}'. Expected 'trail', 'simple', 'acyclic', 'walk', or 'none'."
                    ),
                ));
            }
        };
        builder.path_mode(mode);
    }
    if let Some(var_item) = m_dict.get("path_variable")
        && !var_item.is_null()
    {
        let var_path = path.key("path_variable");
        let variable = extract_string(var_item, &var_path, "a string path variable")?;
        builder.path_variable(variable);
    }
    if paths.is_empty() {
        return Err(make_spec_err(
            &paths_path,
            "a match clause needs at least one path; an empty 'paths' list has no pattern and would leave its predicates unattached",
        ));
    }

    let mut produced = false;
    for (p_idx, p_steps) in paths.iter().enumerate() {
        if p_idx > 0 {
            builder.pattern();
        }
        let p_path = paths_path.index(p_idx);
        let steps = expect_spec_array(p_steps, &p_path, "path")?;
        if !steps.is_empty() {
            produced = true;
        }
        build_path_steps_into_builder(builder, steps, depth, &p_path)?;
    }

    if let Some(where_item) = m_dict.get("where")
        && !where_item.is_null()
    {
        build_where_predicates(builder, where_item, depth, &path.key("where"))?;
    }
    Ok(produced)
}

fn apply_mutation_entry(
    builder: &mut QueryBuilder,
    entry: &Value,
    depth: usize,
    path: &SpecPath,
) -> Result<(), SpecError> {
    let array = expect_spec_array(entry, path, "mutation")?;
    check_spec_arity(array, path, "mutation", 1, "[tag, ...]")?;
    let tag_path = path.index(0);
    let tag = extract_string(&array[0], &tag_path, "a string mutation tag")?;
    match tag.as_str() {
        "create" => {
            check_spec_arity_bounded(array, path, "mutation 'create'", 2, 2, "[create, paths]")?;
            builder.create();
            let paths_path = path.index(1);
            let paths = expect_spec_array(&array[1], &paths_path, "mutation 'create' paths")?;
            for (p_idx, p_steps) in paths.iter().enumerate() {
                if p_idx > 0 {
                    builder.pattern();
                }
                let p_path = paths_path.index(p_idx);
                let steps = expect_spec_array(p_steps, &p_path, "mutation 'create' path")?;
                build_path_steps_into_builder(builder, steps, depth, &p_path)?;
            }
        }
        "merge" => {
            check_spec_arity_bounded(
                array,
                path,
                "mutation 'merge'",
                4,
                4,
                "[merge, path, on_create_set, on_match_set]",
            )?;
            builder.merge();
            let path_path = path.index(1);
            let path_steps = expect_spec_array(&array[1], &path_path, "mutation 'merge' path")?;
            build_path_steps_into_builder(builder, path_steps, depth, &path_path)?;

            let on_create_path = path.index(2);
            let on_creates =
                expect_spec_array(&array[2], &on_create_path, "merge 'on_create_set' entries")?;
            for (s_idx, item) in on_creates.iter().enumerate() {
                let item_path = on_create_path.index(s_idx);
                let set_array = expect_spec_array(item, &item_path, "merge 'on_create_set' entry")?;
                check_spec_arity_bounded(
                    set_array,
                    &item_path,
                    "merge 'on_create_set' entry",
                    3,
                    3,
                    "[variable, property, value]",
                )?;
                let var = extract_string(&set_array[0], &item_path.index(0), "a string variable")?;
                let prop = extract_string(&set_array[1], &item_path.index(1), "a string property")?;
                let value =
                    value_to_node_handle(builder, &set_array[2], depth, &item_path.index(2))?;
                builder.on_create_set_expr(var, prop, value);
            }

            let on_match_path = path.index(3);
            let on_matches =
                expect_spec_array(&array[3], &on_match_path, "merge 'on_match_set' entries")?;
            for (s_idx, item) in on_matches.iter().enumerate() {
                let item_path = on_match_path.index(s_idx);
                let set_array = expect_spec_array(item, &item_path, "merge 'on_match_set' entry")?;
                check_spec_arity_bounded(
                    set_array,
                    &item_path,
                    "merge 'on_match_set' entry",
                    3,
                    3,
                    "[variable, property, value]",
                )?;
                let var = extract_string(&set_array[0], &item_path.index(0), "a string variable")?;
                let prop = extract_string(&set_array[1], &item_path.index(1), "a string property")?;
                let value =
                    value_to_node_handle(builder, &set_array[2], depth, &item_path.index(2))?;
                builder.on_match_set_expr(var, prop, value);
            }
        }
        "set" => {
            check_spec_arity_bounded(
                array,
                path,
                "mutation 'set'",
                3,
                4,
                "[set, variable, map] or [set, variable, property, value]",
            )?;
            let var = extract_string(&array[1], &path.index(1), "a string variable")?;
            if array.len() == 3 {
                let value = value_to_node_handle(builder, &array[2], depth, &path.index(2))?;
                builder.set_merge_expr(var, value);
            } else {
                let prop = extract_string(&array[2], &path.index(2), "a string property")?;
                let value = value_to_node_handle(builder, &array[3], depth, &path.index(3))?;
                builder.set_property_expr(var, prop, value);
            }
        }
        "delete" => {
            check_spec_arity_bounded(
                array,
                path,
                "mutation 'delete'",
                3,
                3,
                "[delete, detach, targets]",
            )?;
            let detach = extract_bool(&array[1], &path.index(1), "a boolean")?;
            let targets =
                extract_string_array(&array[2], &path.index(2), "an array of string variables")?;
            if detach {
                builder.detach_delete(targets);
            } else {
                builder.delete(targets);
            }
        }
        "remove" => {
            check_spec_arity_bounded(
                array,
                path,
                "mutation 'remove'",
                3,
                3,
                "[remove, variable, property]",
            )?;
            let var = extract_string(&array[1], &path.index(1), "a string variable")?;
            let prop = extract_string(&array[2], &path.index(2), "a string property")?;
            builder.remove_property(var, prop);
        }
        other => {
            return Err(make_spec_err(
                &tag_path,
                format!(
                    "Unknown mutation tag: '{other}'. Expected 'create', 'merge', 'set', 'delete', or 'remove'."
                ),
            ));
        }
    }
    Ok(())
}

fn apply_with_clause(
    builder: &mut QueryBuilder,
    value: &Value,
    depth: usize,
    path: &SpecPath,
) -> Result<(), SpecError> {
    let Some(with_dict) = value.as_object() else {
        return Err(make_spec_err(
            path,
            format!(
                "expected a with clause object, got {}",
                json_type_name(value)
            ),
        ));
    };
    reject_unknown_keys(with_dict, path, WITH_SPEC_KEYS, "with clause")?;
    if let Some(w_ver_item) = with_dict.get("spec_version") {
        let version_path = path.key("spec_version");
        let w_ver = extract_u32(w_ver_item, &version_path, "an integer major version number")?;
        if w_ver != SPEC_VERSION {
            return Err(make_spec_err(
                &version_path,
                format!(
                    "Unsupported with clause spec_version: {w_ver}. Supported major versions: {SPEC_VERSION}."
                ),
            ));
        }
    }
    validate_spec_revision(with_dict.get("spec_revision"), path, "The with clause")?;
    let proj_item = with_dict.get("projections").ok_or_else(|| {
        make_spec_err(
            &path.key("projections"),
            "missing required 'projections' in with clause.",
        )
    })?;
    if proj_item.is_null() {
        return Err(make_spec_err(
            &path.key("projections"),
            "missing required 'projections' in with clause.",
        ));
    }
    let proj_path = path.key("projections");
    let projections = expect_spec_array(proj_item, &proj_path, "with_clauses 'projections'")?;
    if projections.is_empty() {
        return Err(make_spec_err(
            &proj_path,
            "a with clause needs at least one projection; an empty projection list would drop its where, order_by, skip and limit",
        ));
    }
    builder.r#with();
    if let Some(distinct_item) = with_dict.get("distinct")
        && !distinct_item.is_null()
    {
        let distinct = extract_bool(distinct_item, &path.key("distinct"), "a boolean")?;
        if distinct {
            builder.distinct(true);
        }
    }
    for (p_idx, p) in projections.iter().enumerate() {
        build_projection_item(builder, p, depth, &proj_path.index(p_idx))?;
    }
    if let Some(where_item) = with_dict.get("where")
        && !where_item.is_null()
    {
        build_where_predicates(builder, where_item, depth, &path.key("where"))?;
    }
    if let Some(order_item) = with_dict.get("order_by")
        && !order_item.is_null()
    {
        let order_path = path.key("order_by");
        let order_entries = expect_spec_array(order_item, &order_path, "with_clauses 'order_by'")?;
        for (o_idx, order_entry) in order_entries.iter().enumerate() {
            build_order_by_entry(
                builder,
                order_entry,
                depth,
                &order_path.index(o_idx),
                "with_clauses 'order_by' entry",
            )?;
        }
    }
    if let Some(skip_item) = with_dict.get("skip")
        && !skip_item.is_null()
    {
        match parse_pagination(skip_item, &path.key("skip"), "skip")? {
            PaginationValue::Count(skip) => {
                builder.skip(skip);
            }
            PaginationValue::Parameter(name) => {
                builder.skip_param(name);
            }
        }
    }
    if let Some(limit_item) = with_dict.get("limit")
        && !limit_item.is_null()
    {
        match parse_pagination(limit_item, &path.key("limit"), "limit")? {
            PaginationValue::Count(limit) => {
                builder.limit(limit);
            }
            PaginationValue::Parameter(name) => {
                builder.limit_param(name);
            }
        }
    }
    Ok(())
}

fn apply_linear_entry(
    builder: &mut QueryBuilder,
    entry: &Value,
    depth: usize,
    path: &SpecPath,
) -> Result<(), SpecError> {
    let array = expect_spec_array(entry, path, "linear_clauses entry")?;
    check_spec_arity(array, path, "linear_clauses entry", 1, "[tag, ...]")?;
    let tag_path = path.index(0);
    let tag = extract_string(&array[0], &tag_path, "a string linear clause tag")?;
    match tag.as_str() {
        "let" => {
            check_spec_arity_bounded(
                array,
                path,
                "linear clause 'let'",
                3,
                3,
                "[let, variable, expression]",
            )?;
            let var = extract_string(&array[1], &path.index(1), "a string variable")?;
            let expr = value_to_node_handle(builder, &array[2], depth, &path.index(2))?;
            builder.let_(var, expr);
        }
        "filter" => {
            check_spec_arity_bounded(
                array,
                path,
                "linear clause 'filter'",
                2,
                2,
                "[filter, predicate]",
            )?;
            let predicate = value_to_node_handle(builder, &array[1], depth, &path.index(1))?;
            builder.filter_(predicate);
        }
        other => {
            return Err(make_spec_err(
                &tag_path,
                format!("Unknown linear clause tag: '{other}'. Expected 'let' or 'filter'."),
            ));
        }
    }
    Ok(())
}

pub(super) fn apply_execution_mode(
    builder: &mut QueryBuilder,
    value: &Value,
    path: &SpecPath,
) -> Result<(), SpecError> {
    let mode_str = extract_string(value, path, "a string execution mode")?;
    match mode_str.as_str() {
        "normal" => {}
        "explain" => {
            builder.explain();
        }
        "profile" => {
            builder.profile();
        }
        "explain_and_profile" => {
            builder.explain();
            builder.profile();
        }
        other => {
            return Err(make_spec_err(
                path,
                format!(
                    "unknown execution_mode '{other}'. Expected 'normal', 'explain', 'profile', or 'explain_and_profile'."
                ),
            ));
        }
    }
    Ok(())
}

fn apply_pipeline_return(
    builder: &mut QueryBuilder,
    value: &Value,
    depth: usize,
    path: &SpecPath,
) -> Result<(), SpecError> {
    let Some(return_dict) = value.as_object() else {
        return Err(make_spec_err(
            path,
            format!(
                "expected a return clause object, got {}",
                json_type_name(value)
            ),
        ));
    };
    reject_unknown_keys(return_dict, path, RETURN_SPEC_KEYS, "return clause")?;
    if let Some(r_ver_item) = return_dict.get("spec_version") {
        let version_path = path.key("spec_version");
        let r_ver = extract_u32(r_ver_item, &version_path, "an integer major version number")?;
        if r_ver != SPEC_VERSION {
            return Err(make_spec_err(
                &version_path,
                format!(
                    "Unsupported return clause spec_version: {r_ver}. Supported major versions: {SPEC_VERSION}."
                ),
            ));
        }
    }
    validate_spec_revision(return_dict.get("spec_revision"), path, "The return clause")?;
    let proj_item = return_dict.get("projections").ok_or_else(|| {
        make_spec_err(
            &path.key("projections"),
            "missing required 'projections' in return clause.",
        )
    })?;
    if proj_item.is_null() {
        return Err(make_spec_err(
            &path.key("projections"),
            "missing required 'projections' in return clause.",
        ));
    }
    let proj_path = path.key("projections");
    let projections = expect_spec_array(proj_item, &proj_path, "return 'projections'")?;
    if projections.is_empty() {
        return Err(make_spec_err(
            &proj_path,
            "a return clause needs at least one projection",
        ));
    }
    builder.r#return();
    if let Some(distinct_item) = return_dict.get("distinct")
        && !distinct_item.is_null()
    {
        let distinct = extract_bool(distinct_item, &path.key("distinct"), "a boolean")?;
        if distinct {
            builder.distinct(true);
        }
    }
    for (p_idx, p) in projections.iter().enumerate() {
        build_projection_item(builder, p, depth, &proj_path.index(p_idx))?;
    }
    if let Some(order_item) = return_dict.get("order_by")
        && !order_item.is_null()
    {
        let order_path = path.key("order_by");
        let order_entries = expect_spec_array(order_item, &order_path, "return 'order_by'")?;
        for (o_idx, order_entry) in order_entries.iter().enumerate() {
            build_order_by_entry(
                builder,
                order_entry,
                depth,
                &order_path.index(o_idx),
                "return 'order_by' entry",
            )?;
        }
    }
    if let Some(skip_item) = return_dict.get("skip")
        && !skip_item.is_null()
    {
        match parse_pagination(skip_item, &path.key("skip"), "skip")? {
            PaginationValue::Count(skip) => {
                builder.skip(skip);
            }
            PaginationValue::Parameter(name) => {
                builder.skip_param(name);
            }
        }
    }
    if let Some(limit_item) = return_dict.get("limit")
        && !limit_item.is_null()
    {
        match parse_pagination(limit_item, &path.key("limit"), "limit")? {
            PaginationValue::Count(limit) => {
                builder.limit(limit);
            }
            PaginationValue::Parameter(name) => {
                builder.limit_param(name);
            }
        }
    }
    Ok(())
}

/// Returns the projection spec of a nested query's final RETURN, if it has one.
pub(super) fn spec_query_return_projections(query: &Value) -> Option<&Vec<Value>> {
    let dict = query.as_object()?;
    if let Some(branches) = dict.get("union").or_else(|| dict.get("union_all")) {
        let first = branches.as_array()?.first()?;
        return spec_query_return_projections(first);
    }
    if let Some(pipeline) = dict.get("pipeline").and_then(Value::as_array) {
        for item in pipeline.iter().rev() {
            if let Some(return_value) = item.as_object().and_then(|item| item.get("return"))
                && let Some(projections) = return_value
                    .as_object()
                    .and_then(|return_dict| return_dict.get("projections"))
                    .and_then(Value::as_array)
            {
                return Some(projections);
            }
        }
        return None;
    }
    dict.get("projections").and_then(Value::as_array)
}

/// True when a nested query spec ends with a RETURN projection.
fn spec_query_has_return(query: &Value) -> bool {
    spec_query_return_projections(query).is_some()
}

/// Resolves the output names a nested CALL subquery binds into the outer scope.
///
/// A unit subquery has no RETURN and binds nothing. A wildcard RETURN has no
/// statically known names, so it binds nothing here; the AST scope validator
/// rejects wildcard CALL bodies.
fn spec_query_output_names(query: &Value) -> Vec<String> {
    let Some(projections) = spec_query_return_projections(query) else {
        return Vec::new();
    };
    projections
        .iter()
        .filter_map(spec_projection_column_name)
        .collect()
}

fn build_pipeline(
    builder: &mut QueryBuilder,
    items: &[Value],
    depth: usize,
    path: &SpecPath,
) -> Result<bool, SpecError> {
    if items.is_empty() {
        return Err(make_spec_err(
            path,
            "a pipeline needs at least one clause item",
        ));
    }
    let mut produced = false;
    let mut saw_return = false;
    let mut last_with: Option<usize> = None;
    for (index, item) in items.iter().enumerate() {
        let item_path = path.index(index);
        let Some(dict) = item.as_object() else {
            return Err(make_spec_err(
                &item_path,
                format!(
                    "expected a pipeline clause object, got {}",
                    json_type_name(item)
                ),
            ));
        };
        let mut keys = dict.keys();
        let Some(tag) = keys.next() else {
            return Err(make_spec_err(
                &item_path,
                "a pipeline clause object needs exactly one clause key",
            ));
        };
        if keys.next().is_some() {
            return Err(make_spec_err(
                &item_path,
                "a pipeline clause object needs exactly one clause key; split it into separate pipeline items",
            ));
        }
        if !PIPELINE_ITEM_KEYS.contains(&tag.as_str()) {
            return Err(make_spec_err(
                &item_path.key(tag),
                format!(
                    "unknown pipeline clause key '{tag}'. Expected one of: {}.",
                    PIPELINE_ITEM_KEYS.join(", ")
                ),
            ));
        }
        if saw_return {
            return Err(make_spec_err(
                &item_path,
                "a 'return' clause must be the last pipeline item",
            ));
        }
        let value = &dict[tag];
        let value_path = item_path.key(tag);
        match tag.as_str() {
            "load_csv" => {
                apply_load_csv_value(builder, value, &value_path)?;
                produced = true;
            }
            "unwind" => {
                apply_unwind_entry(builder, value, depth, &value_path, true)?;
                produced = true;
            }
            "match" => {
                produced |= apply_match_clause(builder, value, depth, &value_path)?;
            }
            "linear" => {
                apply_linear_entry(builder, value, depth, &value_path)?;
                produced = true;
            }
            "with" => {
                apply_with_clause(builder, value, depth, &value_path)?;
                produced = true;
                last_with = Some(index);
            }
            "mutation" => {
                apply_mutation_entry(builder, value, depth, &value_path)?;
                produced = true;
            }
            "call" => {
                apply_procedure_call(builder, value, depth, &value_path)?;
                produced = true;
            }
            "call_subquery" => {
                apply_call_subquery(builder, value, depth, &value_path)?;
                produced = true;
            }
            "return" => {
                apply_pipeline_return(builder, value, depth, &value_path)?;
                produced = true;
                saw_return = true;
            }
            _ => {
                return Err(make_spec_err(
                    &value_path,
                    format!("unsupported pipeline clause key '{tag}'"),
                ));
            }
        }
    }
    // A procedure call is not a complete query unless it is the only clause or
    // a RETURN or write clause follows it. The engines reject a query that ends
    // with CALL after other clauses (`Query cannot conclude with CALL`).
    let last_call = items.iter().enumerate().rev().find_map(|(index, item)| {
        item.as_object()
            .filter(|dict| dict.contains_key("call"))
            .map(|_| index)
    });
    if let Some(call_index) = last_call
        && items.len() > 1
    {
        let closed_after_call = items[call_index + 1..].iter().any(|item| {
            item.as_object()
                .and_then(|dict| dict.keys().next())
                .is_some_and(|tag| tag == "mutation" || tag == "return")
        });
        if !closed_after_call {
            return Err(make_spec_err(
                &path.index(call_index).key("call"),
                "a procedure call that is not the only pipeline item needs a RETURN or a write clause after it: the engines reject a query that ends with CALL. Add a 'return' or 'mutation' item after the call",
            ));
        }
    }

    // An anonymous CALL subquery that returns columns is also not a complete
    // query at the end of a pipeline; a unit (write-only) call may end it.
    let last_call_subquery = items.iter().enumerate().rev().find_map(|(index, item)| {
        item.as_object()
            .filter(|dict| dict.contains_key("call_subquery"))
            .map(|_| index)
    });
    if let Some(call_index) = last_call_subquery {
        let closed_after_call = items[call_index + 1..].iter().any(|item| {
            item.as_object()
                .and_then(|dict| dict.keys().next())
                .is_some_and(|tag| tag == "mutation" || tag == "return")
        });
        let returns = items[call_index]
            .as_object()
            .and_then(|dict| dict.get("call_subquery"))
            .and_then(|value| value.as_object())
            .and_then(|dict| dict.get("query"))
            .is_some_and(spec_query_has_return);
        if !closed_after_call && returns {
            return Err(make_spec_err(
                &path.index(call_index).key("call_subquery"),
                "a CALL subquery that returns columns needs a RETURN or a write clause after it: the engines reject a query that ends with a returning CALL. Add a 'return' or 'mutation' item after the call_subquery, or make the body write-only",
            ));
        }
        // A unit body may end the pipeline, but a tail of only linear items (the
        // filter flushed after the call, or LET/FILTER) ends with WITH/FILTER.
        let linear_only_tail = !items[call_index + 1..].is_empty()
            && items[call_index + 1..].iter().all(|item| {
                item.as_object()
                    .and_then(|dict| dict.keys().next())
                    .is_some_and(|tag| tag == "linear")
            });
        if !returns && linear_only_tail {
            return Err(make_spec_err(
                &path.index(call_index).key("call_subquery"),
                "a unit CALL subquery followed only by a filter or LET needs a RETURN or a write clause after it: the engines reject a query that ends with WITH or FILTER. Add a 'return' or 'mutation' item after the call_subquery, or move the filter into the subquery body",
            ));
        }
    }

    // A statement that ends in WITH is not a complete query. Mutations and a
    // RETURN item close it, so only a WITH with neither after it is rejected.
    if let Some(with_index) = last_with {
        let closed = items[with_index + 1..].iter().any(|item| {
            item.as_object()
                .and_then(|dict| dict.keys().next())
                .is_some_and(|tag| tag == "mutation" || tag == "return")
        });
        if !closed {
            let trailing_index = items.len() - 1;
            let trailing_tag = items[trailing_index]
                .as_object()
                .and_then(|dict| dict.keys().next())
                .map(String::as_str)
                .unwrap_or("clause");
            if trailing_index != with_index {
                return Err(make_spec_err(
                    &path.index(trailing_index),
                    format!(
                        "a query cannot end with a '{trailing_tag}' pipeline item; add a 'return' or a write ('mutation') item after it to close the statement. The last 'with' item at {} leaves no root projection, so the trailing '{trailing_tag}' item has nothing to project",
                        path.index(with_index).pointer()
                    ),
                ));
            }
            return Err(make_spec_err(
                &path.index(with_index),
                "a query ending in WITH needs root projections; add a non-empty root 'projections' list to close the statement with RETURN",
            ));
        }
    }
    Ok(produced)
}

fn output_columns(
    arena: &QueryAstArena,
    root: NodeHandle,
    path: &SpecPath,
) -> Result<Vec<crate::emitters::UnionOutputName>, SpecError> {
    match arena
        .get(root)
        .map_err(|error| make_spec_err(path, error.to_string()))?
    {
        AstNode::QueryStatement { .. } => {
            let Some(return_clause) = arena
                .get(root)
                .map_err(|error| make_spec_err(path, error.to_string()))?
                .query_return_clause()
            else {
                return Err(make_spec_err(
                    path,
                    "a UNION branch must end with a RETURN clause",
                ));
            };
            let AstNode::ReturnClause { projections, .. } = arena
                .get(return_clause)
                .map_err(|error| make_spec_err(path, error.to_string()))?
            else {
                return Err(make_spec_err(
                    path,
                    "a UNION branch RETURN clause is not a return node",
                ));
            };
            projections
                .iter()
                .map(|projection| {
                    crate::emitters::union_output_name(arena, projection)
                        .map_err(|error| make_spec_err(path, error.to_string()))
                })
                .collect()
        }
        AstNode::UnionStatement { queries, .. } => {
            let Some(&first) = queries.first() else {
                return Err(make_spec_err(
                    path,
                    "a UNION branch needs at least one query",
                ));
            };
            output_columns(arena, first, path)
        }
        _ => Err(make_spec_err(path, "expected a complete query statement")),
    }
}

fn branch_output_columns(
    branch: &QueryBuilder,
    path: &SpecPath,
) -> Result<Vec<crate::emitters::UnionOutputName>, SpecError> {
    let (arena, root) = branch
        .clone()
        .try_build_unchecked()
        .map_err(|error| make_spec_err(path, error.to_string()))?;
    output_columns(&arena, root, path)
}

fn build_union(
    builder: &mut QueryBuilder,
    items: &[Value],
    all: bool,
    depth: usize,
    path: &SpecPath,
    parent_scope: Option<&SpecScope>,
) -> Result<Vec<String>, SpecError> {
    if items.len() < 2 {
        return Err(make_spec_err(
            path,
            "a union needs at least 2 branch query specs",
        ));
    }
    let mut built: Vec<(QueryBuilder, Vec<crate::emitters::UnionOutputName>)> =
        Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let branch_path = path.index(index);
        let Some(dict) = item.as_object() else {
            return Err(make_spec_err(
                &branch_path,
                format!("expected a query spec object, got {}", json_type_name(item)),
            ));
        };
        if present_value(dict, "execution_mode").is_some() {
            return Err(make_spec_err(
                &branch_path.key("execution_mode"),
                "a union branch cannot carry 'execution_mode'; it applies to the whole statement, so put it on the union root",
            ));
        }
        let is_nested_union =
            present_value(dict, "union").is_some() || present_value(dict, "union_all").is_some();
        let has_nested_order_by = present_value(dict, "order_by")
            .and_then(Value::as_array)
            .is_some_and(|entries| !entries.is_empty());
        if is_nested_union
            && (has_nested_order_by
                || present_value(dict, "skip").is_some()
                || present_value(dict, "limit").is_some())
        {
            return Err(make_spec_err(
                &branch_path,
                "a nested union branch cannot carry its own ORDER BY/SKIP/LIMIT; the outer union combines every branch, so move the ordering and pagination to the union root or run the nested union as a separate query",
            ));
        }
        let mut branch = QueryBuilder::new();
        build_query_internal(
            &mut branch,
            dict,
            depth + 1,
            &branch_path,
            false,
            parent_scope,
        )?;
        validate_complete_spec_scope_with_scope(dict, &branch_path, depth + 1, parent_scope)?;
        let columns = branch_output_columns(&branch, &branch_path)?;
        built.push((branch, columns));
    }

    let expected = built
        .first()
        .map(|(_, columns)| columns.clone())
        .unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    for column in &expected {
        if !seen.insert(column.name.as_str()) {
            return Err(make_spec_err(
                &path.index(0),
                format!(
                    "UNION branch 1 returns duplicate output column name '{}'; every union output column must have a unique name. Give the projections distinct aliases",
                    column.name
                ),
            ));
        }
    }
    for (index, (_, columns)) in built.iter().enumerate().skip(1) {
        let branch_path = path.index(index);
        let branch_number = index + 1;
        if columns.len() != expected.len() {
            return Err(make_spec_err(
                &branch_path,
                format!(
                    "UNION branch {branch_number} returns {} column(s), expected {} to match branch 1",
                    columns.len(),
                    expected.len()
                ),
            ));
        }
        for (column_index, (actual, wanted)) in columns.iter().zip(expected.iter()).enumerate() {
            if actual.name != wanted.name {
                return Err(make_spec_err(
                    &branch_path,
                    format!(
                        "UNION branch {branch_number} column {} is '{}', expected '{}' to match branch 1; give every branch projection the same alias in the same order",
                        column_index + 1,
                        actual.name,
                        wanted.name
                    ),
                ));
            }
        }
    }
    for (index, (_, columns)) in built.iter().enumerate() {
        for (column_index, column) in columns.iter().enumerate() {
            if column.contains_literal {
                return Err(make_spec_err(
                    &path.index(index),
                    format!(
                        "UNION branch {} column {} `{}` needs an alias: a literal in a branch projection is compiled to a generated parameter, so the emitted column names differ between branches even when the expressions match. Add `AS <name>`",
                        index + 1,
                        column_index + 1,
                        column.name
                    ),
                ));
            }
        }
    }

    let mut built = built.into_iter();
    let Some((mut combined, _)) = built.next() else {
        return Err(make_spec_err(
            path,
            "a union needs at least 2 branch query specs",
        ));
    };
    for (branch, _) in built {
        if all {
            combined.union_all(branch);
        } else {
            combined.union(branch);
        }
    }
    if let Some(error) = combined.take_build_error() {
        return Err(make_spec_err(path, error));
    }
    *builder = combined;
    Ok(expected.into_iter().map(|column| column.name).collect())
}

fn is_output_column_order_entry(entry: &Value) -> bool {
    let Some(sequence) = entry.as_array() else {
        return false;
    };
    if sequence.len() != 2 {
        return false;
    }
    let Some(expression) = sequence[0].as_array() else {
        return false;
    };
    expression.len() == 2
        && expression[0].as_str() == Some("ident")
        && expression[1].as_str().is_some_and(|name| !name.is_empty())
}

pub(super) fn build_pipeline_or_union(
    builder: &mut QueryBuilder,
    spec: &Map<String, Value>,
    depth: usize,
    path: &SpecPath,
    parent_scope: Option<&SpecScope>,
) -> Result<(), SpecError> {
    let pipeline_item = present_value(spec, "pipeline");
    let union_item = present_value(spec, "union");
    let union_all_item = present_value(spec, "union_all");

    if union_item.is_some() && union_all_item.is_some() {
        return Err(make_spec_err(
            &path.key("union_all"),
            "'union' and 'union_all' cannot both be present; use exactly one operator for the whole set combination",
        ));
    }
    if pipeline_item.is_some() && (union_item.is_some() || union_all_item.is_some()) {
        let conflict = if union_item.is_some() {
            "union"
        } else {
            "union_all"
        };
        return Err(make_spec_err(
            &path.key("pipeline"),
            format!(
                "'pipeline' cannot be combined with '{conflict}'; put each branch's clauses in its own query spec"
            ),
        ));
    }

    if let Some(pipeline) = pipeline_item {
        for key in LEGACY_CLAUSE_KEYS {
            if present_value(spec, key).is_some() {
                return Err(make_spec_err(
                    &path.key("pipeline"),
                    format!(
                        "'pipeline' cannot be combined with the legacy top-level key '{key}'; move that clause into the pipeline list"
                    ),
                ));
            }
        }
        let items_path = path.key("pipeline");
        let items = expect_spec_array(pipeline, &items_path, "pipeline")?;
        let produced = build_pipeline(builder, items, depth, &items_path)?;
        if let Some(mode) = present_value(spec, "execution_mode") {
            apply_execution_mode(builder, mode, &path.key("execution_mode"))?;
        }
        if !produced {
            return Err(make_spec_err(
                &items_path,
                "a pipeline needs at least one clause item",
            ));
        }
        validate_pipeline_scope(items, &items_path, depth, parent_scope)?;
        return Ok(());
    }

    let (key, all, value) = if let Some(value) = union_item {
        ("union", false, value)
    } else if let Some(value) = union_all_item {
        ("union_all", true, value)
    } else {
        return Err(make_spec_err(
            path,
            "expected a pipeline or union query spec",
        ));
    };

    for legacy in UNION_FORBIDDEN_KEYS {
        if present_value(spec, legacy).is_some() {
            return Err(make_spec_err(
                &path.key(legacy),
                format!(
                    "'{key}' cannot be combined with the clause key '{legacy}'; put clauses inside each branch query spec"
                ),
            ));
        }
    }
    let union_path = path.key(key);
    let items = expect_spec_array(value, &union_path, key)?;
    let output_names = build_union(builder, items, all, depth, &union_path, parent_scope)?;

    if let Some(order_item) = present_value(spec, "order_by") {
        let order_path = path.key("order_by");
        let order_entries = expect_spec_array(order_item, &order_path, "order_by")?;
        let scope = SpecScope {
            names: output_names.iter().cloned().collect(),
            valid_identifiers: true,
        };
        let hints = ScopeHints::default();
        for (index, entry) in order_entries.iter().enumerate() {
            let entry_path = order_path.index(index);
            if !is_output_column_order_entry(entry) {
                return Err(make_spec_err(
                    &entry_path,
                    "whole-union ORDER BY may only reference an output column by name; write [[\"ident\", name], direction]",
                ));
            }
            let name = entry
                .as_array()
                .and_then(|sequence| sequence.first())
                .and_then(Value::as_array)
                .and_then(|expression| expression.get(1))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let plain_name = !name.is_empty()
                && name
                    .chars()
                    .next()
                    .is_some_and(|first| first == '_' || first.is_alphabetic())
                && name.chars().all(|ch| ch == '_' || ch.is_alphanumeric());
            if !plain_name && !output_names.iter().any(|column| column == name) {
                return Err(make_spec_err(
                    &entry_path,
                    format!(
                        "whole-union ORDER BY cannot read '{name}': it is not one of the union output columns ({}); order by an output column name",
                        output_names.join(", ")
                    ),
                ));
            }
            validate_order_by_scope(
                entry,
                &entry_path,
                &scope,
                ScopeClause::RootOrderBy {
                    only_projected: true,
                },
                &hints,
                ScopeGate {
                    last_with: None,
                    projections: None,
                },
                depth,
            )?;
            build_order_by_entry(
                builder,
                entry,
                depth,
                &order_path.index(index),
                "order_by entry",
            )?;
        }
    }
    if let Some(skip_item) = present_value(spec, "skip") {
        match parse_pagination(skip_item, &path.key("skip"), "skip")? {
            PaginationValue::Count(skip) => {
                builder.skip(skip);
            }
            PaginationValue::Parameter(name) => {
                builder.skip_param(name);
            }
        }
    }
    if let Some(limit_item) = present_value(spec, "limit") {
        match parse_pagination(limit_item, &path.key("limit"), "limit")? {
            PaginationValue::Count(limit) => {
                builder.limit(limit);
            }
            PaginationValue::Parameter(name) => {
                builder.limit_param(name);
            }
        }
    }
    if let Some(mode) = present_value(spec, "execution_mode") {
        apply_execution_mode(builder, mode, &path.key("execution_mode"))?;
    }
    Ok(())
}

fn validate_unwind_scope(
    value: &Value,
    path: &SpecPath,
    scope: &mut SpecScope,
    last_with: Option<usize>,
    hints: &ScopeHints,
    depth: usize,
) -> Result<(), SpecError> {
    let Some(sequence) = value.as_array() else {
        return Ok(());
    };
    if let Some(source) = sequence.first()
        && source.as_str().is_none()
    {
        validate_expr_scope(
            source,
            &path.index(0),
            scope,
            ScopeClause::LinearLet,
            last_with,
            hints,
            depth,
        )?;
    }
    if let Some(alias) = array_string(sequence, 1) {
        scope.bind(&alias);
    }
    Ok(())
}

fn validate_pipeline_scope(
    items: &[Value],
    path: &SpecPath,
    depth: usize,
    initial_scope: Option<&SpecScope>,
) -> Result<(), SpecError> {
    let mut scope = initial_scope.cloned().unwrap_or_default();
    let mut last_with = None;
    let hints = ScopeHints::default();
    for (index, item) in items.iter().enumerate() {
        let item_path = path.index(index);
        let Some(dict) = item.as_object() else {
            continue;
        };
        let Some(tag) = dict.keys().next() else {
            continue;
        };
        let value = &dict[tag];
        match tag.as_str() {
            "load_csv" => {
                if let Some(sequence) = value.as_array()
                    && let Some(alias) = array_string(sequence, 2)
                {
                    scope.bind(&alias);
                }
            }
            "unwind" => {
                validate_unwind_scope(
                    value,
                    &item_path.key(tag),
                    &mut scope,
                    last_with,
                    &hints,
                    depth,
                )?;
            }
            "match" | "linear" | "mutation" => {
                let keys = ScopeKeys::pipeline(index);
                let mut clause = Map::new();
                // Every pipeline item is one clause entry, so wrap it in the
                // single-element list the scope walker expects.
                let value = Value::Array(vec![value.clone()]);
                let key = match tag.as_str() {
                    "match" => keys.matches,
                    "linear" => keys.linear_clauses,
                    _ => keys.mutations,
                };
                clause.insert(key.to_string(), value);
                validate_spec_scope_inner(
                    &clause, &item_path, &mut scope, depth, &keys, last_with,
                )?;
            }
            "call" => {
                let Some(call_dict) = value.as_object() else {
                    continue;
                };
                if let Some(arguments) = call_dict.get("arguments").and_then(Value::as_array) {
                    let arguments_path = item_path.key("call").key("arguments");
                    for (argument_index, argument) in arguments.iter().enumerate() {
                        if argument.is_null() {
                            continue;
                        }
                        validate_expr_scope(
                            argument,
                            &arguments_path.index(argument_index),
                            &scope,
                            ScopeClause::ProcedureCall,
                            last_with,
                            &hints,
                            depth,
                        )?;
                    }
                }
                if let Some(yields) = call_dict.get("yield").and_then(Value::as_array) {
                    let yield_path = item_path.key("call").key("yield");
                    for (yield_index, item) in yields.iter().enumerate() {
                        let Some(entry) = item.as_str() else {
                            continue;
                        };
                        if let Some(output) = crate::emitters::yield_item_output_name(entry) {
                            if scope.contains(output) {
                                return Err(make_spec_err(
                                    &yield_path.index(yield_index),
                                    format!(
                                        "yield output name `{output}` is already bound earlier in the pipeline: each YIELD entry must bind a new name; rename it with '<field> AS <alias>'"
                                    ),
                                ));
                            }
                            scope.bind(output);
                        }
                    }
                }
            }
            "with" => {
                let keys = ScopeKeys::pipeline(index);
                let mut clause = Map::new();
                clause.insert(
                    keys.with_clauses.to_string(),
                    Value::Array(vec![value.clone()]),
                );
                validate_spec_scope_inner(&clause, &item_path, &mut scope, depth, &keys, None)?;
                last_with = Some(index);
            }
            "call_subquery" => {
                let Some(call_dict) = value.as_object() else {
                    continue;
                };
                let call_path = item_path.key("call_subquery");
                if let Some(imports) = call_dict.get("import").and_then(Value::as_array) {
                    let import_path = call_path.key("import");
                    for (import_index, entry) in imports.iter().enumerate() {
                        let Some(name) = entry.as_str() else {
                            continue;
                        };
                        if !scope.contains(name) {
                            return Err(make_spec_err(
                                &import_path.index(import_index),
                                format!(
                                    "CALL subquery import `{name}` is not in scope: an imported variable must be bound by an earlier clause"
                                ),
                            ));
                        }
                    }
                }
                if let Some(query) = call_dict.get("query") {
                    for name in spec_query_output_names(query) {
                        if scope.contains(&name) {
                            return Err(make_spec_err(
                                &call_path.key("query"),
                                format!(
                                    "CALL subquery output `{name}` is already bound in the outer scope: rename the subquery's RETURN alias so it does not shadow an outer variable"
                                ),
                            ));
                        }
                        scope.bind(&name);
                    }
                }
            }
            "return" => {
                let Some(return_dict) = value.as_object() else {
                    continue;
                };
                let mut clause = Map::new();
                for key in ["projections", "distinct", "order_by"] {
                    if let Some(value) = return_dict.get(key) {
                        clause.insert(key.to_string(), value.clone());
                    }
                }
                validate_spec_scope_inner(
                    &clause,
                    &item_path.key("return"),
                    &mut scope,
                    depth,
                    &ScopeKeys::pipeline(index),
                    last_with,
                )?;
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn validate_complete_spec_scope_with_scope(
    spec: &Map<String, Value>,
    path: &SpecPath,
    depth: usize,
    initial_scope: Option<&SpecScope>,
) -> Result<(), SpecError> {
    if let Some(pipeline) = present_value(spec, "pipeline") {
        if let Some(items) = pipeline.as_array() {
            return validate_pipeline_scope(items, &path.key("pipeline"), depth, initial_scope);
        }
        return Ok(());
    }
    if let Some(union) = present_value(spec, "union") {
        if let Some(items) = union.as_array() {
            for (index, item) in items.iter().enumerate() {
                if let Some(dict) = item.as_object() {
                    validate_complete_spec_scope_with_scope(
                        dict,
                        &path.key("union").index(index),
                        depth + 1,
                        initial_scope,
                    )?;
                }
            }
        }
        return Ok(());
    }
    if let Some(union_all) = present_value(spec, "union_all") {
        if let Some(items) = union_all.as_array() {
            for (index, item) in items.iter().enumerate() {
                if let Some(dict) = item.as_object() {
                    validate_complete_spec_scope_with_scope(
                        dict,
                        &path.key("union_all").index(index),
                        depth + 1,
                        initial_scope,
                    )?;
                }
            }
        }
        return Ok(());
    }
    validate_spec_scope_with_scope(spec, path, depth, initial_scope)
}
