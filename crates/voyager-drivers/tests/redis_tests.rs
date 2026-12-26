//! Unit tests for Redis RESP2/RESP3 protocol engine, FalkorDB result parsing, and Arrow conversion.

use bytes::BytesMut;
use std::collections::HashMap;
use tokio_util::codec::{Decoder, Encoder};

use voyager_drivers::params::{ParamTimezone, ParamValue};
use voyager_drivers::redis::{
    FalkorCompactResult, FalkorGraphSchema, FalkorNode, FalkorQueryResult, FalkorRelationship,
    FalkorStatistics, RespCodec, RespValue, decode_compact_cell, format_cypher_with_params,
};

#[test]
fn test_resp2_simple_types_encoding_and_decoding() {
    // SimpleString
    let val = RespValue::SimpleString("OK".to_string());
    assert_eq!(val.to_bytes(), b"+OK\r\n");
    let mut buf = BytesMut::from(&val.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(val));

    // Error
    let err = RespValue::Error("ERR unknown command".to_string());
    assert_eq!(err.to_bytes(), b"-ERR unknown command\r\n");
    let mut buf = BytesMut::from(&err.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(err));

    // Integer
    let int_val = RespValue::Integer(42);
    assert_eq!(int_val.to_bytes(), b":42\r\n");
    let mut buf = BytesMut::from(&int_val.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(int_val));

    // Negative Integer
    let neg_val = RespValue::Integer(-100);
    assert_eq!(neg_val.to_bytes(), b":-100\r\n");
    let mut buf = BytesMut::from(&neg_val.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(neg_val));
}

#[test]
fn test_resp2_bulk_strings_and_arrays() {
    // Non-empty BulkString
    let bulk = RespValue::BulkString(Some(b"hello world".to_vec()));
    assert_eq!(bulk.to_bytes(), b"$11\r\nhello world\r\n");
    let mut buf = BytesMut::from(&bulk.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(bulk));

    // Empty BulkString
    let empty_bulk = RespValue::BulkString(Some(vec![]));
    assert_eq!(empty_bulk.to_bytes(), b"$0\r\n\r\n");
    let mut buf = BytesMut::from(&empty_bulk.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(empty_bulk));

    // Null BulkString ($-1)
    let null_bulk = RespValue::BulkString(None);
    assert_eq!(null_bulk.to_bytes(), b"$-1\r\n");
    assert!(null_bulk.is_null());
    let mut buf = BytesMut::from(&null_bulk.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(null_bulk));

    // Array of elements
    let arr = RespValue::Array(Some(vec![
        RespValue::SimpleString("foo".to_string()),
        RespValue::Integer(10),
    ]));
    assert_eq!(arr.to_bytes(), b"*2\r\n+foo\r\n:10\r\n");
    let mut buf = BytesMut::from(&arr.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(arr));

    // Null Array (*-1)
    let null_arr = RespValue::Array(None);
    assert_eq!(null_arr.to_bytes(), b"*-1\r\n");
    assert!(null_arr.is_null());
    let mut buf = BytesMut::from(&null_arr.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(null_arr));
}

#[test]
fn test_resp3_data_types() {
    // Null (_)
    let null_val = RespValue::Null;
    assert_eq!(null_val.to_bytes(), b"_\r\n");
    assert!(null_val.is_null());
    let mut buf = BytesMut::from(&null_val.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(null_val));

    // Boolean (#t, #f)
    let b_true = RespValue::Boolean(true);
    let b_false = RespValue::Boolean(false);
    assert_eq!(b_true.to_bytes(), b"#t\r\n");
    assert_eq!(b_false.to_bytes(), b"#f\r\n");
    let mut buf = BytesMut::from(&b_true.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(b_true));
    let mut buf = BytesMut::from(&b_false.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(b_false));

    // Double (,42.125)
    let d = RespValue::Double(42.125);
    let mut buf = BytesMut::from(&d.to_bytes()[..]);
    let parsed = RespValue::parse(&mut buf).unwrap().unwrap();
    assert!((parsed.as_f64().unwrap() - 42.125).abs() < 1e-5);

    // Double Infinity / NaN
    let pos_inf = RespValue::Double(f64::INFINITY);
    let neg_inf = RespValue::Double(f64::NEG_INFINITY);
    assert_eq!(pos_inf.to_bytes(), b",inf\r\n");
    assert_eq!(neg_inf.to_bytes(), b",-inf\r\n");
    let mut buf = BytesMut::from(&pos_inf.to_bytes()[..]);
    assert_eq!(
        RespValue::parse(&mut buf).unwrap(),
        Some(RespValue::Double(f64::INFINITY))
    );

    // BlobError (!21\r\nSYNTAX invalid syntax\r\n)
    let blob_err = RespValue::BlobError(b"SYNTAX invalid syntax".to_vec());
    assert_eq!(blob_err.to_bytes(), b"!21\r\nSYNTAX invalid syntax\r\n");
    let mut buf = BytesMut::from(&blob_err.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(blob_err));

    // VerbatimString (=15\r\ntxt:Some format\r\n)
    let verbatim = RespValue::VerbatimString {
        format: *b"txt",
        text: b"Some format".to_vec(),
    };
    assert_eq!(verbatim.to_bytes(), b"=15\r\ntxt:Some format\r\n");
    let mut buf = BytesMut::from(&verbatim.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(verbatim));

    // BigNumber ((3492890328409238509324850943850943825024385)
    let big_num = RespValue::BigNumber("3492890328409238509324850943850943825024385".to_string());
    assert_eq!(
        big_num.to_bytes(),
        b"(3492890328409238509324850943850943825024385\r\n"
    );
    let mut buf = BytesMut::from(&big_num.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(big_num));

    // Map (%2\r\n+key1\r\n:100\r\n+key2\r\n:200\r\n)
    let map = RespValue::Map(vec![
        (
            RespValue::SimpleString("key1".to_string()),
            RespValue::Integer(100),
        ),
        (
            RespValue::SimpleString("key2".to_string()),
            RespValue::Integer(200),
        ),
    ]);
    let mut buf = BytesMut::from(&map.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(map));

    // Set (~2\r\n+item1\r\n+item2\r\n)
    let set = RespValue::Set(vec![
        RespValue::SimpleString("item1".to_string()),
        RespValue::SimpleString("item2".to_string()),
    ]);
    let mut buf = BytesMut::from(&set.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(set));

    // Push (>1\r\n+pubsub_msg\r\n)
    let push = RespValue::Push(vec![RespValue::SimpleString("pubsub_msg".to_string())]);
    assert_eq!(push.to_bytes(), b">1\r\n+pubsub_msg\r\n");
    let mut buf = BytesMut::from(&push.to_bytes()[..]);
    assert_eq!(RespValue::parse(&mut buf).unwrap(), Some(push));
}

#[test]
fn test_resp_codec_partial_frames() {
    let mut codec = RespCodec::new();
    let mut buf = BytesMut::new();

    // Incomplete SimpleString
    buf.extend_from_slice(b"+OK");
    assert_eq!(codec.decode(&mut buf).unwrap(), None);

    // Complete the line
    buf.extend_from_slice(b"\r\n");
    assert_eq!(
        codec.decode(&mut buf).unwrap(),
        Some(RespValue::SimpleString("OK".to_string()))
    );
    assert!(buf.is_empty());

    // Incomplete BulkString header
    buf.extend_from_slice(b"$5\r\nhe");
    assert_eq!(codec.decode(&mut buf).unwrap(), None);

    // Complete BulkString payload
    buf.extend_from_slice(b"llo\r\n");
    assert_eq!(
        codec.decode(&mut buf).unwrap(),
        Some(RespValue::BulkString(Some(b"hello".to_vec())))
    );
    assert!(buf.is_empty());
}

#[test]
fn test_resp_codec_encoder() {
    let mut codec = RespCodec::new();
    let mut buf = BytesMut::new();

    let val = RespValue::Array(Some(vec![
        RespValue::BulkString(Some(b"GRAPH.QUERY".to_vec())),
        RespValue::BulkString(Some(b"social".to_vec())),
        RespValue::BulkString(Some(b"MATCH (n) RETURN n".to_vec())),
    ]));

    codec.encode(val, &mut buf).unwrap();
    assert_eq!(
        &buf[..],
        b"*3\r\n$11\r\nGRAPH.QUERY\r\n$6\r\nsocial\r\n$18\r\nMATCH (n) RETURN n\r\n"
    );
}

#[test]
fn test_falkor_node_parsing() {
    // FalkorDB node structure in RESP:
    // [[ "id", 10 ], [ "labels", [ "Person", "Employee" ] ], [ "properties", [ [ "name", "Alice" ], [ "age", 30 ] ] ]]
    let raw = RespValue::Array(Some(vec![
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(b"id".to_vec())),
            RespValue::Integer(10),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(b"labels".to_vec())),
            RespValue::Array(Some(vec![
                RespValue::BulkString(Some(b"Person".to_vec())),
                RespValue::BulkString(Some(b"Employee".to_vec())),
            ])),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(b"properties".to_vec())),
            RespValue::Array(Some(vec![
                RespValue::Array(Some(vec![
                    RespValue::BulkString(Some(b"name".to_vec())),
                    RespValue::BulkString(Some(b"Alice".to_vec())),
                ])),
                RespValue::Array(Some(vec![
                    RespValue::BulkString(Some(b"age".to_vec())),
                    RespValue::Integer(30),
                ])),
            ])),
        ])),
    ]));

    let node = FalkorNode::parse(&raw).expect("Failed to parse FalkorNode");
    assert_eq!(node.id, 10);
    assert_eq!(node.labels, vec!["Person", "Employee"]);
    assert_eq!(node.properties.get("name").unwrap().as_str(), Some("Alice"));
    assert_eq!(node.properties.get("age").unwrap().as_i64(), Some(30));

    let bolt_node = node.to_bolt_node();
    assert_eq!(bolt_node.id, 10);
    assert_eq!(bolt_node.labels, vec!["Person", "Employee"]);
    assert_eq!(
        bolt_node.properties.get("name").unwrap().as_str(),
        Some("Alice")
    );
}

#[test]
fn test_falkor_relationship_parsing() {
    // FalkorDB edge structure in RESP:
    // [[ "id", 55 ], [ "type", "KNOWS" ], [ "src_node", 10 ], [ "dest_node", 20 ], [ "properties", [ [ "since", 2021 ] ] ]]
    let raw = RespValue::Array(Some(vec![
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(b"id".to_vec())),
            RespValue::Integer(55),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(b"type".to_vec())),
            RespValue::BulkString(Some(b"KNOWS".to_vec())),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(b"src_node".to_vec())),
            RespValue::Integer(10),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(b"dest_node".to_vec())),
            RespValue::Integer(20),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(b"properties".to_vec())),
            RespValue::Array(Some(vec![RespValue::Array(Some(vec![
                RespValue::BulkString(Some(b"since".to_vec())),
                RespValue::Integer(2021),
            ]))])),
        ])),
    ]));

    let rel = FalkorRelationship::parse(&raw).expect("Failed to parse FalkorRelationship");
    assert_eq!(rel.id, 55);
    assert_eq!(rel.rel_type, "KNOWS");
    assert_eq!(rel.src_node, 10);
    assert_eq!(rel.dest_node, 20);
    assert_eq!(rel.properties.get("since").unwrap().as_i64(), Some(2021));

    let bolt_rel = rel.to_bolt_relationship();
    assert_eq!(bolt_rel.id, 55);
    assert_eq!(bolt_rel.rel_type, "KNOWS");
    assert_eq!(bolt_rel.start_node_id, 10);
    assert_eq!(bolt_rel.end_node_id, 20);
}

#[test]
fn test_falkor_statistics_parsing() {
    let raw = vec![
        RespValue::BulkString(Some(b"Nodes created: 2".to_vec())),
        RespValue::BulkString(Some(b"Properties set: 5".to_vec())),
        RespValue::BulkString(Some(b"Relationships created: 1".to_vec())),
        RespValue::BulkString(Some(b"Cached execution: 1".to_vec())),
        RespValue::BulkString(Some(
            b"Query internal execution time: 0.456789 milliseconds".to_vec(),
        )),
    ];

    let stats = FalkorStatistics::parse(&raw);
    assert_eq!(stats.nodes_created, 2);
    assert_eq!(stats.properties_set, 5);
    assert_eq!(stats.relationships_created, 1);
    assert!(stats.cached_execution);
    assert!((stats.internal_execution_time_ms - 0.456789).abs() < 1e-4);

    let summary = stats.to_query_summary();
    assert_eq!(summary.nodes_created, 2);
    assert_eq!(summary.properties_set, 5);
    assert_eq!(summary.relationships_created, 1);
    assert_eq!(summary.execution_time_ms, 0); // floor of 0.45 ms
}

#[test]
fn test_falkor_query_result_to_arrow_record_batch() {
    // Simulate 3-element RESP response: [Headers, Rows, Statistics]
    let headers = RespValue::Array(Some(vec![
        RespValue::BulkString(Some(b"name".to_vec())),
        RespValue::BulkString(Some(b"age".to_vec())),
        RespValue::BulkString(Some(b"score".to_vec())),
        RespValue::BulkString(Some(b"active".to_vec())),
    ]));

    let rows = RespValue::Array(Some(vec![
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(b"Alice".to_vec())),
            RespValue::Integer(30),
            RespValue::Double(95.5),
            RespValue::Boolean(true),
        ])),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(b"Bob".to_vec())),
            RespValue::Integer(25),
            RespValue::Double(88.0),
            RespValue::Boolean(false),
        ])),
        RespValue::Array(Some(vec![
            RespValue::Null,
            RespValue::Null,
            RespValue::Null,
            RespValue::Null,
        ])),
    ]));

    let statistics = RespValue::Array(Some(vec![
        RespValue::BulkString(Some(b"Cached execution: 0".to_vec())),
        RespValue::BulkString(Some(
            b"Query internal execution time: 1.25 milliseconds".to_vec(),
        )),
    ]));

    let full_resp = RespValue::Array(Some(vec![headers, rows, statistics]));
    let query_res = FalkorQueryResult::parse(full_resp).expect("Failed to parse FalkorQueryResult");

    assert_eq!(query_res.columns, vec!["name", "age", "score", "active"]);
    assert_eq!(query_res.rows.len(), 3);

    // Convert to Arrow RecordBatch
    let batch = query_res
        .to_record_batch()
        .expect("Failed to convert to Arrow RecordBatch");

    assert_eq!(batch.num_columns(), 4);
    assert_eq!(batch.num_rows(), 3);

    use arrow_array::{Array, BooleanArray, Float64Array, Int64Array, StringArray};
    use arrow_schema::DataType;

    // Col 0: Utf8
    assert_eq!(batch.schema().field(0).data_type(), &DataType::Utf8);
    let str_col = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(str_col.value(0), "Alice");
    assert_eq!(str_col.value(1), "Bob");
    assert!(str_col.is_null(2));

    // Col 1: Int64
    assert_eq!(batch.schema().field(1).data_type(), &DataType::Int64);
    let int_col = batch
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .unwrap();
    assert_eq!(int_col.value(0), 30);
    assert_eq!(int_col.value(1), 25);
    assert!(int_col.is_null(2));

    // Col 2: Float64
    assert_eq!(batch.schema().field(2).data_type(), &DataType::Float64);
    let float_col = batch
        .column(2)
        .as_any()
        .downcast_ref::<Float64Array>()
        .unwrap();
    assert_eq!(float_col.value(0), 95.5);
    assert_eq!(float_col.value(1), 88.0);
    assert!(float_col.is_null(2));

    // Col 3: Boolean
    assert_eq!(batch.schema().field(3).data_type(), &DataType::Boolean);
    let bool_col = batch
        .column(3)
        .as_any()
        .downcast_ref::<BooleanArray>()
        .unwrap();
    assert!(bool_col.value(0));
    assert!(!bool_col.value(1));
    assert!(bool_col.is_null(2));
}

#[test]
fn test_format_cypher_with_params() {
    let mut params = HashMap::new();
    params.insert("name".to_string(), serde_json::json!("Alice").into());
    params.insert("age".to_string(), serde_json::json!(30).into());
    params.insert("active".to_string(), serde_json::json!(true).into());

    let query = "MATCH (n:Person {name: $name, age: $age}) RETURN n";
    let formatted = format_cypher_with_params(query, &params).unwrap();

    assert!(formatted.starts_with("CYPHER "));
    assert!(formatted.contains("name=\"Alice\""));
    assert!(formatted.contains("age=30"));
    assert!(formatted.contains("active=true"));
    assert!(formatted.ends_with(query));

    // Empty params returns unchanged query
    let empty_params = HashMap::new();
    let unchanged = format_cypher_with_params(query, &empty_params).unwrap();
    assert_eq!(unchanged, query);
}

#[test]
fn test_format_cypher_list_of_maps_and_nested() {
    let mut params = HashMap::new();
    params.insert(
        "batch".to_string(),
        serde_json::json!([
            {"pid": 1, "name": "Alice", "tags": ["admin", "staff"]},
            {"pid": 2, "name": "Bob", "tags": []}
        ])
        .into(),
    );

    let query = "UNWIND $batch AS row MERGE (n:Zz {pid: row.pid}) SET n.name = row.name";
    let formatted = format_cypher_with_params(query, &params).unwrap();

    assert!(formatted.starts_with("CYPHER "));
    assert!(formatted.contains(
        r#"batch=[{name: "Alice", pid: 1, tags: ["admin", "staff"]}, {name: "Bob", pid: 2, tags: []}]"#
    ));
    assert!(formatted.ends_with(query));
}

#[test]
fn test_format_cypher_hostile_strings() {
    let mut params = HashMap::new();
    params.insert(
        "hostile".to_string(),
        serde_json::json!("hello \"world\" \\ \n \r \t 🚀 \u{2603}").into(),
    );

    let query = "RETURN $hostile";
    let formatted = format_cypher_with_params(query, &params).unwrap();

    assert!(formatted.contains(r#"hostile="hello \"world\" \\ \n \r \t 🚀 ☃""#));
}

#[test]
fn test_format_cypher_non_plain_identifier_keys() {
    let mut params = HashMap::new();
    params.insert(
        "data".to_string(),
        serde_json::json!({
            "plain_key": 1,
            "dash-key": 2,
            "dot.key": 3,
            "key with space": 4,
            "123lead_num": 5,
        })
        .into(),
    );

    let query = "RETURN $data";
    let formatted = format_cypher_with_params(query, &params).unwrap();

    assert!(formatted.contains("plain_key: 1"));
    assert!(formatted.contains("`dash-key`: 2"));
    assert!(formatted.contains("`dot.key`: 3"));
    assert!(formatted.contains("`key with space`: 4"));
    assert!(formatted.contains("`123lead_num`: 5"));
}

#[test]
fn test_format_cypher_empty_map_key_is_backtick_quoted() {
    let mut params = HashMap::new();
    params.insert(
        "data".to_string(),
        serde_json::json!({
            "": 1,
            "plain": 2,
        })
        .into(),
    );

    let formatted = format_cypher_with_params("RETURN $data", &params).unwrap();
    assert!(formatted.contains("``: 1"));
    assert!(formatted.contains("plain: 2"));
}

#[test]
fn test_format_cypher_backtick_in_key_rejected() {
    let mut params = HashMap::new();
    params.insert(
        "data".to_string(),
        serde_json::json!({
            "invalid`key": 42
        })
        .into(),
    );

    let res = format_cypher_with_params("RETURN $data", &params);
    assert!(res.is_err());
    let err_msg = res.unwrap_err().to_string();
    assert!(err_msg.contains("cannot contain backticks"));
}

#[test]
fn test_format_cypher_dollar_prefix_stripped() {
    let mut params = HashMap::new();
    params.insert("$batch".to_string(), serde_json::json!([1, 2, 3]).into());

    let query = "UNWIND $batch AS x RETURN x";
    let formatted = format_cypher_with_params(query, &params).unwrap();

    assert!(formatted.starts_with("CYPHER batch=[1, 2, 3] "));
}

#[test]
fn test_format_cypher_null_and_bool_and_numbers() {
    let mut params = HashMap::new();
    params.insert("n".to_string(), serde_json::Value::Null.into());
    params.insert("t".to_string(), serde_json::json!(true).into());
    params.insert("f".to_string(), serde_json::json!(false).into());
    params.insert("i".to_string(), serde_json::json!(-42).into());
    params.insert("fl".to_string(), serde_json::json!(12.345).into());

    let formatted = format_cypher_with_params("RETURN 1", &params).unwrap();
    assert!(formatted.contains("f=false"));
    assert!(formatted.contains("fl=12.345"));
    assert!(formatted.contains("i=-42"));
    assert!(formatted.contains("n=null"));
    assert!(formatted.contains("t=true"));
}

#[test]
fn test_falkor_compact_result_decodes_entities_paths_lists_and_maps() {
    use arrow_array::cast::AsArray;

    let schema = FalkorGraphSchema {
        version: Some(3),
        labels: vec!["ZzS".to_string(), "ZzExtra".to_string()],
        relationships: vec!["ZK".to_string()],
        properties: vec!["name".to_string(), "w".to_string()],
    };

    // Node A: id=10, labels=[0,1], props=[[0, 2, "A"]]
    let compact_node_a = RespValue::Array(Some(vec![
        RespValue::Integer(8),
        RespValue::Array(Some(vec![
            RespValue::Integer(10),
            RespValue::Array(Some(vec![RespValue::Integer(0), RespValue::Integer(1)])),
            RespValue::Array(Some(vec![RespValue::Array(Some(vec![
                RespValue::Integer(0),
                RespValue::Integer(2),
                RespValue::BulkString(Some(b"A".to_vec())),
            ]))])),
        ])),
    ]));

    // Node B: id=20, labels=[0], props=[[0, 2, "B"]]
    let compact_node_b = RespValue::Array(Some(vec![
        RespValue::Integer(8),
        RespValue::Array(Some(vec![
            RespValue::Integer(20),
            RespValue::Array(Some(vec![RespValue::Integer(0)])),
            RespValue::Array(Some(vec![RespValue::Array(Some(vec![
                RespValue::Integer(0),
                RespValue::Integer(2),
                RespValue::BulkString(Some(b"B".to_vec())),
            ]))])),
        ])),
    ]));

    // Edge K: id=30, rel=0 ("ZK"), src=10, dst=20, props=[[1, 3, 1]]
    let compact_edge_k = RespValue::Array(Some(vec![
        RespValue::Integer(7),
        RespValue::Array(Some(vec![
            RespValue::Integer(30),
            RespValue::Integer(0),
            RespValue::Integer(10),
            RespValue::Integer(20),
            RespValue::Array(Some(vec![RespValue::Array(Some(vec![
                RespValue::Integer(1),
                RespValue::Integer(3),
                RespValue::Integer(1),
            ]))])),
        ])),
    ]));

    // Path p = (a)-[k]->(b)
    let compact_path = RespValue::Array(Some(vec![
        RespValue::Integer(9),
        RespValue::Array(Some(vec![
            RespValue::Array(Some(vec![
                RespValue::Integer(6),
                RespValue::Array(Some(vec![compact_node_a.clone(), compact_node_b.clone()])),
            ])),
            RespValue::Array(Some(vec![
                RespValue::Integer(6),
                RespValue::Array(Some(vec![compact_edge_k.clone()])),
            ])),
        ])),
    ]));

    // List collect(b) and Map {node: a}
    let compact_list = RespValue::Array(Some(vec![
        RespValue::Integer(6),
        RespValue::Array(Some(vec![compact_node_b])),
    ]));
    let compact_map = RespValue::Array(Some(vec![
        RespValue::Integer(10),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(b"node".to_vec())),
            compact_node_a.clone(),
        ])),
    ]));

    // Sanity check decode_compact_cell directly
    match decode_compact_cell(&compact_node_a, &schema).unwrap() {
        voyager_drivers::bolt::BoltValue::Node(n) => assert_eq!(n.id, 10),
        other => panic!("Expected BoltValue::Node, got {other:?}"),
    }

    // Full FalkorCompactResult response: [columns, rows, stats]
    let resp = RespValue::Array(Some(vec![
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(b"a".to_vec())),
            RespValue::BulkString(Some(b"k".to_vec())),
            RespValue::BulkString(Some(b"p".to_vec())),
            RespValue::BulkString(Some(b"bs".to_vec())),
            RespValue::BulkString(Some(b"m".to_vec())),
        ])),
        RespValue::Array(Some(vec![RespValue::Array(Some(vec![
            compact_node_a,
            compact_edge_k,
            compact_path,
            compact_list,
            compact_map,
        ]))])),
        RespValue::Array(Some(vec![RespValue::BulkString(Some(
            b"Graph version: 3".to_vec(),
        ))])),
    ]));

    let parsed = FalkorCompactResult::parse(resp).unwrap();
    assert_eq!(parsed.graph_version, Some(3));
    assert!(!parsed.needs_schema_refresh(Some(&schema)));
    assert!(parsed.needs_schema_refresh(None));

    let qr = parsed.to_query_result(&schema).unwrap();
    let batch = &qr.batches[0];
    let batch_schema = batch.schema();
    assert_eq!(
        batch_schema
            .field(0)
            .metadata()
            .get("voyager.kind")
            .map(String::as_str),
        Some("node")
    );
    assert_eq!(
        batch_schema
            .field(1)
            .metadata()
            .get("voyager.kind")
            .map(String::as_str),
        Some("relationship")
    );
    assert_eq!(
        batch_schema
            .field(2)
            .metadata()
            .get("voyager.kind")
            .map(String::as_str),
        Some("path")
    );

    let a_json: serde_json::Value =
        serde_json::from_str(batch.column(0).as_string::<i32>().value(0)).unwrap();
    assert_eq!(a_json["kind"], "node");
    assert_eq!(a_json["element_id"], serde_json::Value::Null);
    assert_eq!(a_json["labels"], serde_json::json!(["ZzExtra", "ZzS"]));
    assert_eq!(a_json["properties"], serde_json::json!({"name": "A"}));

    let m_json: serde_json::Value =
        serde_json::from_str(batch.column(4).as_string::<i32>().value(0)).unwrap();
    assert_eq!(m_json["node"]["kind"], "node");
    assert_eq!(m_json["node"]["properties"]["name"], "A");
}

#[test]
fn test_format_cypher_typed_params_and_compact_temporal_decode() {
    let mut params = HashMap::new();
    params.insert(
        "d".to_string(),
        ParamValue::Date {
            year: 2024,
            month: 1,
            day: 2,
        },
    );
    params.insert(
        "t".to_string(),
        ParamValue::Time {
            hour: 14,
            minute: 30,
            second: 15,
            nanosecond: 123_456_000,
            tz_offset_seconds: None,
        },
    );
    params.insert(
        "dt".to_string(),
        ParamValue::DateTime {
            utc_seconds: 1_704_161_045,
            nanosecond: 0,
            tz: ParamTimezone::ZoneId {
                id: "Europe/Berlin".to_string(),
                offset_seconds: 3600,
            },
        },
    );
    params.insert(
        "td".to_string(),
        ParamValue::Duration {
            months: 0,
            days: 2,
            seconds: 3661,
            nanoseconds: 500_000_000,
        },
    );
    params.insert(
        "neg_td".to_string(),
        ParamValue::Duration {
            months: 0,
            days: -1,
            seconds: 86395,
            nanoseconds: 0,
        },
    );
    params.insert(
        "neg_sec".to_string(),
        ParamValue::Duration {
            months: 0,
            days: 0,
            seconds: -5,
            nanoseconds: 0,
        },
    );
    params.insert(
        "u".to_string(),
        ParamValue::Uuid("12345678-1234-5678-1234-567812345678".to_string()),
    );
    params.insert("dec".to_string(), ParamValue::Decimal("123.45".to_string()));
    params.insert("plain".to_string(), ParamValue::from("2024-01-02"));

    let formatted = format_cypher_with_params("RETURN $d", &params).unwrap();
    assert!(formatted.contains(r#"d="2024-01-02""#), "{formatted}");
    assert!(formatted.contains(r#"t="14:30:15.123456""#), "{formatted}");
    assert!(
        formatted.contains(r#"dt="2024-01-02T03:04:05+01:00""#),
        "{formatted}"
    );
    assert!(formatted.contains(r#"td="P2DT1H1M1.5S""#), "{formatted}");
    assert!(
        formatted.contains(r#"neg_td="P-1DT23H59M55S""#),
        "{formatted}"
    );
    assert!(formatted.contains(r#"neg_sec="-PT5S""#), "{formatted}");
    assert!(
        formatted.contains(r#"u="12345678-1234-5678-1234-567812345678""#),
        "{formatted}"
    );
    assert!(formatted.contains("dec=123.45"), "{formatted}");
    assert!(formatted.contains(r#"plain="2024-01-02""#), "{formatted}");

    // Non-finite Decimal rejected like non-finite Float on FalkorDB
    let mut dec_nan = HashMap::new();
    dec_nan.insert("d".to_string(), ParamValue::Decimal("NaN".to_string()));
    assert!(format_cypher_with_params("RETURN $d", &dec_nan).is_err());

    // Bytes rejected cleanly on FalkorDB
    let mut bytes_params = HashMap::new();
    bytes_params.insert("b".to_string(), ParamValue::Bytes(vec![1, 2, 3]));
    assert!(format_cypher_with_params("RETURN $b", &bytes_params).is_err());

    // Compact scalar types 13..=16 decode into temporal BoltValues
    let schema = FalkorGraphSchema::default();
    let date_cell = RespValue::Array(Some(vec![
        RespValue::Integer(14),
        RespValue::Integer(1_704_153_600),
    ]));
    assert_eq!(
        decode_compact_cell(&date_cell, &schema)
            .unwrap()
            .as_date()
            .unwrap()
            .to_iso_string(),
        "2024-01-02"
    );
    let time_cell = RespValue::Array(Some(vec![
        RespValue::Integer(15),
        RespValue::Integer(52215),
    ]));
    assert_eq!(
        decode_compact_cell(&time_cell, &schema)
            .unwrap()
            .as_local_time()
            .unwrap()
            .to_iso_string(),
        "14:30:15"
    );
    let dt_cell = RespValue::Array(Some(vec![
        RespValue::Integer(13),
        RespValue::Integer(1_704_164_645),
    ]));
    assert_eq!(
        decode_compact_cell(&dt_cell, &schema)
            .unwrap()
            .as_local_datetime()
            .unwrap()
            .to_iso_string(),
        "2024-01-02T03:04:05"
    );
    let dur_cell = RespValue::Array(Some(vec![
        RespValue::Integer(16),
        RespValue::Integer(176_461),
    ]));
    assert_eq!(
        decode_compact_cell(&dur_cell, &schema)
            .unwrap()
            .as_duration()
            .unwrap()
            .to_iso_string(),
        "P2DT1H1M1S"
    );
    // Compact durations follow the official relativedelta(timestamp, epoch) split
    // for both positive and negative totals.
    let calendar_cases = [
        (-2_678_400, (-1, 0, 0, 0)),
        (-93_600, (0, -1, -7_200, 0)),
        (-86_400, (0, -1, 0, 0)),
        (-5_270_400, (-2, 0, 0, 0)),
        (-2_592_000, (0, -30, 0, 0)),
        (-5_270_399, (-1, -29, -86_399, 0)),
        (-34_819_200, (-13, -7, 0, 0)),
        (-31_536_000, (-12, 0, 0, 0)),
        (2_851_200, (1, 2, 0, 0)),
        (28_857_600, (11, 0, 0, 0)),
        (31_536_000, (12, 0, 0, 0)),
        (31_622_400, (12, 1, 0, 0)),
        (31_622_401, (12, 1, 1, 0)),
    ];
    for (total_secs, expected) in calendar_cases {
        let cell = RespValue::Array(Some(vec![
            RespValue::Integer(16),
            RespValue::Integer(total_secs),
        ]));
        let duration = *decode_compact_cell(&cell, &schema)
            .unwrap()
            .as_duration()
            .unwrap();
        assert_eq!(
            (
                duration.months,
                duration.days,
                duration.seconds,
                duration.nanoseconds
            ),
            expected,
            "compact duration {total_secs}"
        );
    }
}

#[test]
fn test_format_cypher_float_specials_and_spatial_points() {
    use voyager_drivers::ParamValue;
    use voyager_drivers::redis::transaction::format_cypher_with_params;

    let mut ok_params = HashMap::new();
    ok_params.insert("f".to_string(), ParamValue::Float(3.0));
    ok_params.insert(
        "p2".to_string(),
        ParamValue::Point2D {
            srid: 4326,
            x: 13.405,
            y: 52.52,
        },
    );
    ok_params.insert(
        "p3".to_string(),
        ParamValue::Point3D {
            srid: 9157,
            x: 1.0,
            y: 2.0,
            z: 3.0,
        },
    );
    let rendered = format_cypher_with_params("RETURN $f, $p2, $p3", &ok_params).unwrap();
    assert!(rendered.contains("f=3.0"), "{rendered}");
    assert!(
        rendered.contains("p2={latitude: 52.52, longitude: 13.405}"),
        "{rendered}"
    );
    assert!(
        rendered.contains("p3={srid: 9157, x: 1.0, y: 2.0, z: 3.0}"),
        "{rendered}"
    );

    let mut nan_params = HashMap::new();
    nan_params.insert("f".to_string(), ParamValue::Float(f64::NAN));
    assert!(format_cypher_with_params("RETURN $f", &nan_params).is_err());

    let mut inf_params = HashMap::new();
    inf_params.insert("f".to_string(), ParamValue::Float(f64::INFINITY));
    assert!(format_cypher_with_params("RETURN $f", &inf_params).is_err());
}

#[test]
fn test_falkordb_compact_temporal_errors_tag15_timestamp_and_bolt_rows() {
    use voyager_drivers::redis::graph::{
        FalkorCompactResult, FalkorGraphSchema, decode_compact_cell,
    };
    use voyager_drivers::redis::resp::RespValue;

    let schema = FalkorGraphSchema::default();
    // Malformed payloads on tags 13..=16 return errors instead of silently returning 0
    for tag in [13i64, 14, 15, 16] {
        let bad = RespValue::Array(Some(vec![
            RespValue::Integer(tag),
            RespValue::BulkString(Some(b"bad".to_vec())),
        ]));
        assert!(
            decode_compact_cell(&bad, &schema).is_err(),
            "tag {tag} should fail on non-integer payload"
        );
    }

    // Tag 15 (TIME) carrying a full Unix timestamp (> 86400) decodes via rem_euclid(86400)
    let ts_time = RespValue::Array(Some(vec![
        RespValue::Integer(15),
        RespValue::Integer(1_704_119_415), // 2024-01-01T14:30:15Z
    ]));
    assert_eq!(
        decode_compact_cell(&ts_time, &schema)
            .unwrap()
            .as_local_time()
            .unwrap()
            .to_iso_string(),
        "14:30:15"
    );

    // Scalar-only FalkorCompactResult drops bolt_rows; entity/mixed retains bolt_rows
    let scalar_res = FalkorCompactResult {
        columns: vec!["x".to_string()],
        rows: vec![vec![RespValue::Array(Some(vec![
            RespValue::Integer(3),
            RespValue::Integer(42),
        ]))]],
        statistics: Default::default(),
        graph_version: None,
    }
    .to_query_result(&schema)
    .unwrap();
    assert!(scalar_res.bolt_rows.is_none());
    assert!(scalar_res.result_rows.is_none());

    let mixed_res = FalkorCompactResult {
        columns: vec!["xs".to_string()],
        rows: vec![vec![RespValue::Array(Some(vec![
            RespValue::Integer(6),
            RespValue::Array(Some(vec![
                RespValue::Array(Some(vec![RespValue::Integer(3), RespValue::Integer(1)])),
                RespValue::Array(Some(vec![
                    RespValue::Integer(5),
                    RespValue::BulkString(Some(b"2.5".to_vec())),
                ])),
            ])),
        ]))]],
        statistics: Default::default(),
        graph_version: None,
    }
    .to_query_result(&schema)
    .unwrap();
    assert!(mixed_res.result_rows.is_some());
}

#[test]
fn test_falkordb_result_mode_rows_and_arrow_equivalence() {
    use voyager_drivers::ResultMode;
    use voyager_drivers::redis::graph::{
        FalkorCompactResult, FalkorGraphSchema, decode_compact_cell,
    };
    use voyager_drivers::redis::resp::RespValue;
    use voyager_drivers::value::result::ResultValue;

    let schema = FalkorGraphSchema {
        version: Some(1),
        labels: vec!["Person".to_string()],
        relationships: vec!["KNOWS".to_string()],
        properties: vec!["name".to_string(), "since".to_string()],
    };

    let node1 = RespValue::Array(Some(vec![
        RespValue::Integer(8),
        RespValue::Array(Some(vec![
            RespValue::Integer(1),
            RespValue::Array(Some(vec![RespValue::Integer(0)])),
            RespValue::Array(Some(vec![RespValue::Array(Some(vec![
                RespValue::Integer(0),
                RespValue::Integer(2),
                RespValue::BulkString(Some(b"Alice".to_vec())),
            ]))])),
        ])),
    ]));
    let node2 = RespValue::Array(Some(vec![
        RespValue::Integer(8),
        RespValue::Array(Some(vec![
            RespValue::Integer(2),
            RespValue::Array(Some(vec![RespValue::Integer(0)])),
            RespValue::Array(Some(vec![RespValue::Array(Some(vec![
                RespValue::Integer(0),
                RespValue::Integer(2),
                RespValue::BulkString(Some(b"Bob".to_vec())),
            ]))])),
        ])),
    ]));
    let edge = RespValue::Array(Some(vec![
        RespValue::Integer(7),
        RespValue::Array(Some(vec![
            RespValue::Integer(10),
            RespValue::Integer(0),
            RespValue::Integer(1),
            RespValue::Integer(2),
            RespValue::Array(Some(vec![RespValue::Array(Some(vec![
                RespValue::Integer(1),
                RespValue::Integer(3),
                RespValue::Integer(2024),
            ]))])),
        ])),
    ]));
    let path = RespValue::Array(Some(vec![
        RespValue::Integer(9),
        RespValue::Array(Some(vec![
            RespValue::Array(Some(vec![
                RespValue::Integer(6),
                RespValue::Array(Some(vec![node1.clone(), node2])),
            ])),
            RespValue::Array(Some(vec![
                RespValue::Integer(6),
                RespValue::Array(Some(vec![edge.clone()])),
            ])),
        ])),
    ]));
    let map = RespValue::Array(Some(vec![
        RespValue::Integer(10),
        RespValue::Array(Some(vec![
            RespValue::BulkString(Some(b"k".to_vec())),
            RespValue::Array(Some(vec![RespValue::Integer(3), RespValue::Integer(99)])),
        ])),
    ]));
    let point = RespValue::Array(Some(vec![
        RespValue::Integer(11),
        RespValue::Array(Some(vec![RespValue::Double(52.5), RespValue::Double(13.4)])),
    ]));
    let vecf32 = RespValue::Array(Some(vec![
        RespValue::Integer(12),
        RespValue::Array(Some(vec![RespValue::Double(1.0), RespValue::Double(2.5)])),
    ]));
    let dt = RespValue::Array(Some(vec![
        RespValue::Integer(13),
        RespValue::Integer(1_700_000_000),
    ]));
    let date = RespValue::Array(Some(vec![
        RespValue::Integer(14),
        RespValue::Integer(19_723 * 86_400),
    ]));
    let time = RespValue::Array(Some(vec![
        RespValue::Integer(15),
        RespValue::Integer(3_661),
    ]));
    let dur = RespValue::Array(Some(vec![
        RespValue::Integer(16),
        RespValue::Integer(90_061),
    ]));

    let row = vec![
        RespValue::Array(Some(vec![RespValue::Integer(0), RespValue::Null])),
        RespValue::Array(Some(vec![RespValue::Integer(4), RespValue::Boolean(true)])),
        node1,
        edge,
        path,
        map,
        point,
        vecf32,
        dt,
        date,
        time,
        dur,
    ];
    let expected_rv: Vec<ResultValue> = row
        .iter()
        .map(|cell| ResultValue::from(&decode_compact_cell(cell, &schema).unwrap()))
        .collect();

    let compact = FalkorCompactResult {
        columns: vec![
            "nul", "b", "n", "r", "p", "m", "pt", "vf", "dt", "d", "t", "dur",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        rows: vec![row],
        statistics: Default::default(),
        graph_version: Some(1),
    };

    let leg = compact.to_query_result(&schema).unwrap();
    let rows_res = compact
        .to_query_result_with_mode(&schema, ResultMode::Rows)
        .unwrap();
    let arrow_res = compact
        .to_query_result_with_mode(&schema, ResultMode::Arrow)
        .unwrap();

    assert!(rows_res.batches.is_empty());
    assert!(rows_res.bolt_rows.is_none());
    assert_eq!(rows_res.row_count(), 1);
    assert_eq!(rows_res.result_rows.as_deref(), Some(&vec![expected_rv]));

    assert!(arrow_res.result_rows.is_none());
    assert!(arrow_res.bolt_rows.is_none());

    assert_eq!(
        rows_res.to_record_batch().unwrap().unwrap(),
        leg.to_record_batch().unwrap().unwrap()
    );
    assert_eq!(
        arrow_res.to_record_batch().unwrap().unwrap(),
        leg.to_record_batch().unwrap().unwrap()
    );
}

fn db_constraints_reply(rows: Vec<(&str, &str, Vec<&str>, &str, &str)>) -> RespValue {
    let col = |name: &str| {
        RespValue::Array(Some(vec![
            RespValue::Integer(1),
            RespValue::BulkString(Some(name.as_bytes().to_vec())),
        ]))
    };
    let str_cell = |val: &str| {
        RespValue::Array(Some(vec![
            RespValue::Integer(2),
            RespValue::BulkString(Some(val.as_bytes().to_vec())),
        ]))
    };
    let header = RespValue::Array(Some(vec![
        col("type"),
        col("label"),
        col("properties"),
        col("entitytype"),
        col("status"),
    ]));
    let row_vals = rows
        .into_iter()
        .map(|(kind, label, props, entity, status)| {
            RespValue::Array(Some(vec![
                str_cell(kind),
                str_cell(label),
                RespValue::Array(Some(vec![
                    RespValue::Integer(6),
                    RespValue::Array(Some(props.into_iter().map(str_cell).collect())),
                ])),
                str_cell(entity),
                str_cell(status),
            ]))
        })
        .collect();
    RespValue::Array(Some(vec![
        header,
        RespValue::Array(Some(row_vals)),
        RespValue::Array(Some(vec![RespValue::BulkString(Some(
            b"Query internal execution time: 0.1 milliseconds".to_vec(),
        ))])),
    ]))
}

async fn spawn_mock_resp_server(
    handler: impl Fn(Vec<String>, usize) -> RespValue + Send + Sync + 'static,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    use bytes::BytesMut;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use voyager_drivers::redis::read_resp_value;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = BytesMut::with_capacity(4096);
        let mut cmd_idx = 0usize;
        loop {
            let cmd = match read_resp_value(&mut socket, &mut buf).await {
                Ok(v) => v,
                Err(_) => break,
            };
            let args: Vec<String> = cmd
                .as_array()
                .map(|arr| arr.iter().map(RespValue::to_string_lossy).collect())
                .unwrap_or_default();
            if args.first().is_some_and(|s| s.eq_ignore_ascii_case("QUIT")) {
                let mut out = BytesMut::new();
                RespValue::SimpleString("OK".to_string()).encode(&mut out);
                let _ = socket.write_all(&out).await;
                break;
            }
            let reply = if args
                .first()
                .is_some_and(|s| s.eq_ignore_ascii_case("HELLO"))
            {
                RespValue::Error("ERR unknown command 'HELLO'".to_string())
            } else {
                let r = handler(args, cmd_idx);
                cmd_idx += 1;
                r
            };
            let mut out = BytesMut::new();
            reply.encode(&mut out);
            if socket.write_all(&out).await.is_err() {
                break;
            }
            // Drain check if socket closed
            if buf.capacity() == 0 {
                let _ = socket.read_buf(&mut buf).await;
            }
        }
    });
    (addr, handle)
}

#[tokio::test]
async fn test_redis_graph_constraint_async_poll_operational_and_idempotent() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use voyager_drivers::engine::AsyncConnection;
    use voyager_drivers::redis::RedisConnection;
    use voyager_drivers::uri::ParsedUri;

    let poll_calls = Arc::new(AtomicUsize::new(0));
    let poll_calls_srv = Arc::clone(&poll_calls);

    let (addr, server) = spawn_mock_resp_server(move |args, _| {
        let head = args.first().map(String::as_str).unwrap_or("");
        if head.eq_ignore_ascii_case("GRAPH.CONSTRAINT") {
            let sub = args.get(1).map(String::as_str).unwrap_or("");
            if sub.eq_ignore_ascii_case("CREATE") {
                if poll_calls_srv.load(Ordering::SeqCst) > 0 {
                    return RespValue::Error("Constraint already exists".to_string());
                }
                return RespValue::SimpleString("PENDING".to_string());
            }
            if sub.eq_ignore_ascii_case("DROP") {
                return RespValue::Error(
                    "Unable to drop constraint, no such constraint.".to_string(),
                );
            }
        }
        if head.eq_ignore_ascii_case("GRAPH.RO_QUERY") {
            let n = poll_calls_srv.fetch_add(1, Ordering::SeqCst);
            let status = if n == 0 { "PENDING" } else { "OPERATIONAL" };
            return db_constraints_reply(vec![("UNIQUE", "ZzUser", vec!["email"], "NODE", status)]);
        }
        RespValue::SimpleString("OK".to_string())
    })
    .await;

    let uri = ParsedUri::parse(&format!("falkordb://{addr}/zz_g")).unwrap();
    let mut conn = RedisConnection::connect(&uri).await.unwrap();

    // 1. First CREATE polls PENDING -> OPERATIONAL.
    conn.execute(
        "GRAPH.CONSTRAINT CREATE zz_g UNIQUE NODE ZzUser PROPERTIES 1 email",
        &HashMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(poll_calls.load(Ordering::SeqCst), 2);

    // 2. Re-running CREATE absorbs "Constraint already exists" after verifying OPERATIONAL.
    conn.execute(
        "GRAPH.CONSTRAINT CREATE zz_g UNIQUE NODE ZzUser PROPERTIES 1 email",
        &HashMap::new(),
    )
    .await
    .unwrap();

    // 3. DROP absorbs "no such constraint".
    conn.execute(
        "GRAPH.CONSTRAINT DROP zz_g UNIQUE NODE ZzUser PROPERTIES 1 email",
        &HashMap::new(),
    )
    .await
    .unwrap();

    let _ = conn.close().await;
    server.abort();
}

#[tokio::test]
async fn test_redis_graph_constraint_failed_and_timeout_errors() {
    use std::time::Duration;
    use voyager_drivers::engine::{AsyncConnection, ExecuteOptions, ResultMode};
    use voyager_drivers::redis::RedisConnection;
    use voyager_drivers::uri::ParsedUri;
    use voyager_drivers::{NetError, classify_net_error};

    let (addr, server) = spawn_mock_resp_server(move |args, _| {
        let head = args.first().map(String::as_str).unwrap_or("");
        if head.eq_ignore_ascii_case("GRAPH.CONSTRAINT") {
            return RespValue::SimpleString("PENDING".to_string());
        }
        if head.eq_ignore_ascii_case("GRAPH.RO_QUERY") {
            return db_constraints_reply(vec![
                ("UNIQUE", "ZzFailNode", vec!["email"], "NODE", "FAILED"),
                ("MANDATORY", "ZzSlowNode", vec!["title"], "NODE", "PENDING"),
            ]);
        }
        RespValue::SimpleString("OK".to_string())
    })
    .await;

    let uri = ParsedUri::parse(&format!("falkordb://{addr}/zz_g")).unwrap();
    let mut conn = RedisConnection::connect(&uri).await.unwrap();

    // 1. FAILED constraint raises NetError::SchemaError naming label and properties.
    let err = conn
        .execute(
            "GRAPH.CONSTRAINT CREATE zz_g UNIQUE NODE ZzFailNode PROPERTIES 1 email",
            &HashMap::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, NetError::SchemaError(_)), "got {err:?}");
    assert_eq!(err.code(), voyager_ogm::ErrorCode::SchemaError);
    assert!(classify_net_error(&err).is_semantic());
    let msg = err.to_string();
    assert!(msg.contains("ZzFailNode"), "{msg}");
    assert!(msg.contains("email"), "{msg}");

    // 2. Bounded timeout when constraint never reaches OPERATIONAL.
    let opts = ExecuteOptions::new().with_timeout(Duration::from_millis(60));
    let timeout_err = conn
        .execute_with_options(
            "GRAPH.CONSTRAINT CREATE zz_g MANDATORY NODE ZzSlowNode PROPERTIES 1 title",
            &HashMap::new(),
            ResultMode::Rows,
            &opts,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(timeout_err, NetError::Timeout(_)),
        "got {timeout_err:?}"
    );
    assert!(timeout_err.to_string().contains("ZzSlowNode"));
    assert!(timeout_err.to_string().contains("title"));

    let _ = conn.close().await;
    server.abort();
}

#[test]
fn test_falkordb_constraint_semantic_error_patterns() {
    use voyager_drivers::{NetError, classify_net_error};

    for msg in [
        "FalkorDB query error: unique constraint violation on node of type ZzPerson",
        "FalkorDB query error: mandatory constraint violation: node with label ZzPerson missing property name",
        "Constraint already exists",
        "Unable to drop constraint, no such constraint.",
        "missing supporting exact-match index",
    ] {
        let err = NetError::ExecutionError(msg.to_string());
        assert!(
            classify_net_error(&err).is_semantic(),
            "expected semantic classification for: {msg}"
        );
    }
}
