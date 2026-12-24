// SPDX-License-Identifier: MIT OR Apache-2.0
//! OTLP JSONL encoding for metrics, logs and traces.
//!
//! The output follows the protobuf-JSON conventions used by the OpenTelemetry
//! OTLP receiver: lowerCamelCase field names, 64-bit integer fields as decimal
//! strings and resource/span/trace IDs as lowercase hex. Each helper returns a
//! single JSON document (one JSONL line, without a trailing newline).

use serde::{Serialize, Serializer};

/// An OTLP `AnyValue`.
#[derive(Clone, Debug, PartialEq)]
pub enum AttrValue {
    String(String),
    Int(i64),
    Double(f64),
    Bool(bool),
}

impl Serialize for AttrValue {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        struct StringValue<'a> {
            #[serde(rename = "stringValue")]
            value: &'a str,
        }
        #[derive(Serialize)]
        struct IntValue {
            #[serde(rename = "intValue", serialize_with = "ser_i64_str")]
            value: i64,
        }
        #[derive(Serialize)]
        struct DoubleValue {
            #[serde(rename = "doubleValue")]
            value: f64,
        }
        #[derive(Serialize)]
        struct BoolValue {
            #[serde(rename = "boolValue")]
            value: bool,
        }
        match self {
            AttrValue::String(value) => StringValue { value }.serialize(serializer),
            AttrValue::Int(value) => IntValue { value: *value }.serialize(serializer),
            AttrValue::Double(value) => DoubleValue { value: *value }.serialize(serializer),
            AttrValue::Bool(value) => BoolValue { value: *value }.serialize(serializer),
        }
    }
}

/// An OTLP attribute key/value pair.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct KeyValue {
    pub key: String,
    pub value: AttrValue,
}

/// An OTLP resource.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Resource {
    pub attributes: Vec<KeyValue>,
}

/// Build a resource always carrying `service.name` plus the supplied attributes.
pub fn resource(service_name: &str, attrs: &[KeyValue]) -> Resource {
    let mut attributes = Vec::with_capacity(attrs.len() + 1);
    attributes.push(KeyValue {
        key: "service.name".into(),
        value: AttrValue::String(service_name.into()),
    });
    attributes.extend_from_slice(attrs);
    Resource { attributes }
}

/// How a metric's data points are interpreted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetricKind {
    SumMonotonic,
    Gauge,
}

/// One OTLP number data point.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MetricPoint {
    pub attributes: Vec<KeyValue>,
    #[serde(serialize_with = "ser_u64_str")]
    pub time_unix_nano: u64,
    #[serde(
        rename = "startTimeUnixNano",
        serialize_with = "ser_opt_u64_str",
        skip_serializing_if = "Option::is_none"
    )]
    pub start_unix_nano: Option<u64>,
    #[serde(rename = "asDouble")]
    pub value: f64,
}

/// One OTLP metric.
#[derive(Clone, Debug, PartialEq)]
pub struct Metric {
    pub name: String,
    pub unit: String,
    pub description: String,
    pub kind: MetricKind,
    pub points: Vec<MetricPoint>,
}

impl Serialize for Metric {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Sum<'a> {
            data_points: &'a [MetricPoint],
            aggregation_temporality: u8,
            is_monotonic: bool,
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Gauge<'a> {
            data_points: &'a [MetricPoint],
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct MetricJson<'a> {
            name: &'a str,
            unit: &'a str,
            description: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            sum: Option<Sum<'a>>,
            #[serde(skip_serializing_if = "Option::is_none")]
            gauge: Option<Gauge<'a>>,
        }
        let (sum, gauge) = match self.kind {
            MetricKind::SumMonotonic => (
                Some(Sum {
                    data_points: &self.points,
                    // AGGREGATION_TEMPORALITY_CUMULATIVE
                    aggregation_temporality: 2,
                    is_monotonic: true,
                }),
                None,
            ),
            MetricKind::Gauge => (
                None,
                Some(Gauge {
                    data_points: &self.points,
                }),
            ),
        };
        MetricJson {
            name: &self.name,
            unit: &self.unit,
            description: &self.description,
            sum,
            gauge,
        }
        .serialize(serializer)
    }
}

/// Serialize a metrics batch as one OTLP `MetricsData` JSONL line.
pub fn metrics_jsonl_line(resource: &Resource, scope: &str, metrics: &[Metric]) -> String {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Scope<'a> {
        name: &'a str,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ScopeMetrics<'a> {
        scope: Scope<'a>,
        metrics: &'a [Metric],
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ResourceMetrics<'a> {
        resource: &'a Resource,
        scope_metrics: Vec<ScopeMetrics<'a>>,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct MetricsData<'a> {
        resource_metrics: Vec<ResourceMetrics<'a>>,
    }
    let data = MetricsData {
        resource_metrics: vec![ResourceMetrics {
            resource,
            scope_metrics: vec![ScopeMetrics {
                scope: Scope { name: scope },
                metrics,
            }],
        }],
    };
    serde_json::to_string(&data).expect("OTLP metrics JSON is serializable")
}

/// One OTLP log record.
#[derive(Clone, Debug, PartialEq)]
pub struct LogRecord {
    pub time_unix_nano: u64,
    pub severity_number: u8,
    pub severity_text: String,
    pub body: String,
    pub attributes: Vec<KeyValue>,
}

impl Serialize for LogRecord {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        struct StringValue<'a> {
            #[serde(rename = "stringValue")]
            value: &'a str,
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct LogRecordJson<'a> {
            #[serde(serialize_with = "ser_u64_str")]
            time_unix_nano: u64,
            severity_number: u8,
            severity_text: &'a str,
            body: StringValue<'a>,
            attributes: &'a [KeyValue],
        }
        LogRecordJson {
            time_unix_nano: self.time_unix_nano,
            severity_number: self.severity_number,
            severity_text: &self.severity_text,
            body: StringValue { value: &self.body },
            attributes: &self.attributes,
        }
        .serialize(serializer)
    }
}

/// Serialize a logs batch as one OTLP `LogsData` JSONL line.
pub fn logs_jsonl_line(resource: &Resource, scope: &str, records: &[LogRecord]) -> String {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Scope<'a> {
        name: &'a str,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ScopeLogs<'a> {
        scope: Scope<'a>,
        log_records: &'a [LogRecord],
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ResourceLogs<'a> {
        resource: &'a Resource,
        scope_logs: Vec<ScopeLogs<'a>>,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct LogsData<'a> {
        resource_logs: Vec<ResourceLogs<'a>>,
    }
    let data = LogsData {
        resource_logs: vec![ResourceLogs {
            resource,
            scope_logs: vec![ScopeLogs {
                scope: Scope { name: scope },
                log_records: records,
            }],
        }],
    };
    serde_json::to_string(&data).expect("OTLP logs JSON is serializable")
}

/// One OTLP span event.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SpanEvent {
    #[serde(serialize_with = "ser_u64_str")]
    pub time_unix_nano: u64,
    pub name: String,
    pub attributes: Vec<KeyValue>,
}

/// One OTLP span.
#[derive(Clone, Debug, PartialEq)]
pub struct SpanRecord {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub parent_span_id: Option<[u8; 8]>,
    pub name: String,
    pub start_unix_nano: u64,
    pub end_unix_nano: u64,
    pub attributes: Vec<KeyValue>,
    pub events: Vec<SpanEvent>,
}

impl Serialize for SpanRecord {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct SpanJson<'a> {
            #[serde(serialize_with = "ser_hex16")]
            trace_id: [u8; 16],
            #[serde(serialize_with = "ser_hex8")]
            span_id: [u8; 8],
            #[serde(
                serialize_with = "ser_opt_hex8",
                skip_serializing_if = "Option::is_none"
            )]
            parent_span_id: Option<[u8; 8]>,
            name: &'a str,
            #[serde(rename = "startTimeUnixNano", serialize_with = "ser_u64_str")]
            start_unix_nano: u64,
            #[serde(rename = "endTimeUnixNano", serialize_with = "ser_u64_str")]
            end_unix_nano: u64,
            attributes: &'a [KeyValue],
            events: &'a [SpanEvent],
        }
        SpanJson {
            trace_id: self.trace_id,
            span_id: self.span_id,
            parent_span_id: self.parent_span_id,
            name: &self.name,
            start_unix_nano: self.start_unix_nano,
            end_unix_nano: self.end_unix_nano,
            attributes: &self.attributes,
            events: &self.events,
        }
        .serialize(serializer)
    }
}

/// Serialize a spans batch as one OTLP `TracesData` JSONL line.
pub fn traces_jsonl_line(resource: &Resource, scope: &str, spans: &[SpanRecord]) -> String {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Scope<'a> {
        name: &'a str,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ScopeSpans<'a> {
        scope: Scope<'a>,
        spans: &'a [SpanRecord],
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ResourceSpans<'a> {
        resource: &'a Resource,
        scope_spans: Vec<ScopeSpans<'a>>,
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct TracesData<'a> {
        resource_spans: Vec<ResourceSpans<'a>>,
    }
    let data = TracesData {
        resource_spans: vec![ResourceSpans {
            resource,
            scope_spans: vec![ScopeSpans {
                scope: Scope { name: scope },
                spans,
            }],
        }],
    };
    serde_json::to_string(&data).expect("OTLP traces JSON is serializable")
}

fn ser_u64_str<S>(value: &u64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.collect_str(value)
}

fn ser_i64_str<S>(value: &i64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.collect_str(value)
}

fn ser_opt_u64_str<S>(value: &Option<u64>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match value {
        Some(value) => serializer.serialize_some(&value.to_string()),
        None => serializer.serialize_none(),
    }
}

fn ser_hex16<S>(value: &[u8; 16], serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.collect_str(&hex::encode(value))
}

fn ser_hex8<S>(value: &[u8; 8], serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.collect_str(&hex::encode(value))
}

fn ser_opt_hex8<S>(value: &Option<[u8; 8]>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match value {
        Some(value) => serializer.collect_str(&hex::encode(value)),
        None => serializer.serialize_none(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn parse(line: &str) -> Value {
        assert!(!line.contains('\n'), "one JSON document per line: {line}");
        serde_json::from_str(line).unwrap()
    }

    #[test]
    fn metrics_line_is_otlp_protobuf_json() {
        let res = resource(
            "ghostframe-server",
            &[KeyValue {
                key: "host.name".into(),
                value: AttrValue::String("ignored".into()),
            }],
        );
        let metric = Metric {
            name: "ghostframe.frames".into(),
            unit: "1".into(),
            description: "Frames emitted".into(),
            kind: MetricKind::SumMonotonic,
            points: vec![MetricPoint {
                attributes: vec![KeyValue {
                    key: "codec".into(),
                    value: AttrValue::String("tile".into()),
                }],
                time_unix_nano: 1_700_000_000_000_000_000,
                start_unix_nano: Some(1_699_999_999_000_000_000),
                value: 12.5,
            }],
        };
        let json = parse(&metrics_jsonl_line(&res, "ghostframe", &[metric]));
        let rm = &json["resourceMetrics"][0];
        let attrs = rm["resource"]["attributes"].as_array().unwrap();
        assert_eq!(attrs.len(), 2);
        assert_eq!(attrs[0]["key"], "service.name");
        assert_eq!(attrs[0]["value"]["stringValue"], "ghostframe-server");
        assert_eq!(attrs[1]["key"], "host.name");
        let m = &rm["scopeMetrics"][0]["metrics"][0];
        assert_eq!(rm["scopeMetrics"][0]["scope"]["name"], "ghostframe");
        assert_eq!(m["name"], "ghostframe.frames");
        assert_eq!(m["unit"], "1");
        assert_eq!(m["description"], "Frames emitted");
        assert_eq!(m["sum"]["isMonotonic"], true);
        assert_eq!(m["sum"]["aggregationTemporality"], 2);
        assert!(m.get("gauge").is_none());
        let dp = &m["sum"]["dataPoints"][0];
        assert_eq!(dp["timeUnixNano"], "1700000000000000000");
        assert_eq!(dp["startTimeUnixNano"], "1699999999000000000");
        assert_eq!(dp["asDouble"], 12.5);
        assert_eq!(dp["attributes"][0]["key"], "codec");
        assert_eq!(dp["attributes"][0]["value"]["stringValue"], "tile");
    }

    #[test]
    fn gauge_and_attribute_value_shapes() {
        let res = resource("ghostframe-client", &[]);
        let metric = Metric {
            name: "rtt".into(),
            unit: "ms".into(),
            description: "".into(),
            kind: MetricKind::Gauge,
            points: vec![MetricPoint {
                attributes: vec![
                    KeyValue {
                        key: "i".into(),
                        value: AttrValue::Int(42),
                    },
                    KeyValue {
                        key: "d".into(),
                        value: AttrValue::Double(1.25),
                    },
                    KeyValue {
                        key: "b".into(),
                        value: AttrValue::Bool(true),
                    },
                ],
                time_unix_nano: 9,
                start_unix_nano: None,
                value: 3.0,
            }],
        };
        let json = parse(&metrics_jsonl_line(&res, "scope", &[metric]));
        let m = &json["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0];
        assert!(m.get("sum").is_none());
        let dp = &m["gauge"]["dataPoints"][0];
        assert!(dp.get("startTimeUnixNano").is_none());
        assert_eq!(dp["attributes"][0]["value"]["intValue"], "42");
        assert_eq!(dp["attributes"][1]["value"]["doubleValue"], 1.25);
        assert_eq!(dp["attributes"][2]["value"]["boolValue"], true);
    }

    #[test]
    fn logs_line_is_otlp_protobuf_json() {
        let res = resource("ghostframe-server", &[]);
        let record = LogRecord {
            time_unix_nano: 1_700_000_000_000_000_001,
            severity_number: 9,
            severity_text: "INFO".into(),
            body: "server started".into(),
            attributes: vec![KeyValue {
                key: "component".into(),
                value: AttrValue::String("capture".into()),
            }],
        };
        let json = parse(&logs_jsonl_line(&res, "ghostframe", &[record]));
        let rl = &json["resourceLogs"][0];
        assert_eq!(
            rl["resource"]["attributes"][0]["value"]["stringValue"],
            "ghostframe-server"
        );
        let rec = &rl["scopeLogs"][0]["logRecords"][0];
        assert_eq!(rl["scopeLogs"][0]["scope"]["name"], "ghostframe");
        assert_eq!(rec["timeUnixNano"], "1700000000000000001");
        assert_eq!(rec["severityNumber"], 9);
        assert_eq!(rec["severityText"], "INFO");
        assert_eq!(rec["body"]["stringValue"], "server started");
        assert_eq!(rec["attributes"][0]["key"], "component");
    }

    #[test]
    fn traces_line_has_hex_ids_string_times_and_optional_parent() {
        let res = resource("ghostframe-client", &[]);
        let spans = vec![
            SpanRecord {
                trace_id: [
                    0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x10, 0x32, 0x54, 0x76, 0x98,
                    0xba, 0xdc, 0xfe,
                ],
                span_id: [0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07],
                parent_span_id: Some([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00, 0x11]),
                name: "client.input.capture".into(),
                start_unix_nano: 100,
                end_unix_nano: 250,
                attributes: vec![KeyValue {
                    key: "input.kind".into(),
                    value: AttrValue::String("key".into()),
                }],
                events: vec![SpanEvent {
                    time_unix_nano: 200,
                    name: "queue".into(),
                    attributes: vec![KeyValue {
                        key: "depth".into(),
                        value: AttrValue::Int(1),
                    }],
                }],
            },
            SpanRecord {
                trace_id: [0xff; 16],
                span_id: [0x11; 8],
                parent_span_id: None,
                name: "root".into(),
                start_unix_nano: 0,
                end_unix_nano: 1,
                attributes: vec![],
                events: vec![],
            },
        ];
        let json = parse(&traces_jsonl_line(&res, "ghostframe", &spans));
        let rs = &json["resourceSpans"][0];
        assert_eq!(
            rs["resource"]["attributes"][0]["value"]["stringValue"],
            "ghostframe-client"
        );
        let back = &rs["scopeSpans"][0]["spans"];
        let s = &back[0];
        assert_eq!(rs["scopeSpans"][0]["scope"]["name"], "ghostframe");
        assert_eq!(s["traceId"], "0123456789abcdef1032547698badcfe");
        assert_eq!(s["spanId"], "0001020304050607");
        assert_eq!(s["parentSpanId"], "aabbccddeeff0011");
        assert_eq!(s["name"], "client.input.capture");
        assert_eq!(s["startTimeUnixNano"], "100");
        assert_eq!(s["endTimeUnixNano"], "250");
        assert_eq!(s["attributes"][0]["key"], "input.kind");
        assert_eq!(s["events"][0]["name"], "queue");
        assert_eq!(s["events"][0]["timeUnixNano"], "200");
        assert_eq!(s["events"][0]["attributes"][0]["value"]["intValue"], "1");
        assert!(back[1].get("parentSpanId").is_none());
        assert_eq!(back[1]["attributes"].as_array().unwrap().len(), 0);
    }
}
