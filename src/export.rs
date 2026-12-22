//! OpenTelemetry export in OTLP JSON form, using the GenAI semantic conventions for tool
//! execution (`gen_ai.operation.name = execute_tool`), so tools such as Jaeger and Langfuse can
//! read a ledger without a custom parser.

use crate::store::{Action, Kind};
use serde_json::{Value, json};

fn hex_id(seed: &str, bytes: usize) -> String {
    let h = blake3::hash(seed.as_bytes()).to_hex().to_string();
    h[..bytes * 2].to_string()
}

fn attr(key: &str, v: Value) -> Value {
    let value = match v {
        Value::Bool(b) => json!({ "boolValue": b }),
        // OTLP JSON carries 64-bit integers as strings to survive JavaScript parsers
        Value::Number(n) if n.is_i64() => json!({ "intValue": n.to_string() }),
        Value::String(s) => json!({ "stringValue": s }),
        other => json!({ "stringValue": other.to_string() }),
    };
    json!({ "key": key, "value": value })
}

fn span(a: &Action) -> Value {
    let tool = a.tool.clone().unwrap_or_else(|| a.kind.to_string());
    let start = a.time_ms as i128 * 1_000_000;
    let end = a.end_time_ms.unwrap_or(a.time_ms) as i128 * 1_000_000;
    let mut attrs = vec![
        attr("gen_ai.operation.name", json!("execute_tool")),
        attr("gen_ai.tool.name", json!(tool)),
        attr("gen_ai.agent.name", json!(a.agent)),
        attr("gen_ai.conversation.id", json!(a.session)),
        attr("footprints.action.id", json!(a.id)),
        attr("footprints.action.kind", json!(a.kind.as_str())),
        attr("footprints.action.status", json!(a.status.as_str())),
        attr("footprints.reversible", json!(a.reversible)),
    ];
    match a.kind {
        Kind::Command => attrs.push(attr("process.command_line", json!(a.target))),
        Kind::Network => attrs.push(attr("url.full", json!(a.target))),
        _ => attrs.push(attr("file.path", json!(a.target))),
    }
    if let Some(id) = &a.tool_use_id {
        attrs.push(attr("gen_ai.tool.call.id", json!(id)));
    }
    if let Some(i) = &a.intent {
        attrs.push(attr("footprints.intent", json!(i)));
    }
    if let Some(h) = &a.pre_hash {
        attrs.push(attr("footprints.pre_image", json!(h)));
    }
    if let Some(h) = &a.post_hash {
        attrs.push(attr("footprints.post_image", json!(h)));
    }
    let mut s = json!({
        "traceId": hex_id(&format!("session:{}", a.session), 16),
        "spanId": hex_id(&format!("action:{}", a.id), 8),
        "name": format!("execute_tool {tool}"),
        "kind": 1,
        "startTimeUnixNano": start.to_string(),
        "endTimeUnixNano": end.to_string(),
        "attributes": attrs,
    });
    if let Some(p) = a.parent_id {
        s["parentSpanId"] = json!(hex_id(&format!("action:{p}"), 8));
    }
    s
}

pub fn otel(actions: &[Action]) -> Value {
    json!({
        "resourceSpans": [{
            "resource": {
                "attributes": [
                    attr("service.name", json!("footprints")),
                    attr("service.version", json!(env!("CARGO_PKG_VERSION"))),
                ]
            },
            "scopeSpans": [{
                "scope": { "name": "footprints", "version": env!("CARGO_PKG_VERSION") },
                "spans": actions.iter().map(span).collect::<Vec<_>>(),
            }]
        }]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Status;

    fn get(span: &Value, key: &str) -> Option<Value> {
        span["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["key"] == key)
            .map(|a| a["value"].clone())
    }

    #[test]
    fn attribute_values_use_the_otlp_json_encodings() {
        assert_eq!(
            attr("b", json!(true)),
            json!({ "key": "b", "value": { "boolValue": true } })
        );
        // a 64-bit integer is a string, so JavaScript readers keep every digit
        assert_eq!(
            attr("i", json!(9_007_199_254_740_993_i64)),
            json!({ "key": "i", "value": { "intValue": "9007199254740993" } })
        );
        assert_eq!(
            attr("s", json!("text")),
            json!({ "key": "s", "value": { "stringValue": "text" } })
        );
        assert_eq!(
            attr("f", json!(1.5)),
            json!({ "key": "f", "value": { "stringValue": "1.5" } })
        );
    }

    #[test]
    fn each_kind_names_its_target_attribute() {
        let cases = [
            (Kind::Command, "process.command_line", "make test"),
            (Kind::Network, "url.full", "https://example.com/"),
            (Kind::FileWrite, "file.path", "/work/a.txt"),
            (Kind::FileCreate, "file.path", "/work/b.txt"),
            (Kind::FileDelete, "file.path", "/work/c.txt"),
        ];
        let keys = ["process.command_line", "url.full", "file.path"];
        for (kind, key, target) in cases {
            let mut a = Action::new("agent", "s", kind, target);
            a.id = 9;
            let s = span(&a);
            assert_eq!(get(&s, key), Some(json!({ "stringValue": target })), "{s}");
            for other in keys.iter().filter(|o| **o != key) {
                assert_eq!(get(&s, other), None, "{kind}: {other}");
            }
            // with no tool recorded the kind stands in for its name
            assert_eq!(s["name"], format!("execute_tool {kind}"));
            assert_eq!(
                get(&s, "footprints.action.id"),
                Some(json!({ "intValue": "9" }))
            );
        }
    }

    #[test]
    fn the_end_time_falls_back_to_the_start() {
        let mut a = Action::new("agent", "s", Kind::Command, "true");
        a.time_ms = 1_700_000_000_123;
        let s = span(&a);
        assert_eq!(s["startTimeUnixNano"], "1700000000123000000");
        assert_eq!(s["endTimeUnixNano"], "1700000000123000000");
        a.end_time_ms = Some(1_700_000_000_456);
        assert_eq!(span(&a)["endTimeUnixNano"], "1700000000456000000");
    }

    #[test]
    fn optional_fields_become_attributes_only_when_set() {
        let mut a = Action::new("agent", "sess", Kind::FileWrite, "/w/f");
        a.id = 2;
        let bare = span(&a);
        for key in [
            "gen_ai.tool.call.id",
            "footprints.intent",
            "footprints.pre_image",
            "footprints.post_image",
        ] {
            assert_eq!(get(&bare, key), None, "{key}");
        }
        assert!(bare.get("parentSpanId").is_none());

        a.tool = Some("Write".into());
        a.tool_use_id = Some("tu_1".into());
        a.intent = Some("fix it".into());
        a.pre_hash = Some("aa".into());
        a.post_hash = Some("bb".into());
        a.parent_id = Some(1);
        a.status = Status::Undone;
        a.reversible = true;
        let s = span(&a);
        assert_eq!(s["name"], "execute_tool Write");
        let text = |v: &str| Some(json!({ "stringValue": v }));
        assert_eq!(get(&s, "gen_ai.tool.name"), text("Write"));
        assert_eq!(get(&s, "gen_ai.tool.call.id"), text("tu_1"));
        assert_eq!(get(&s, "footprints.intent"), text("fix it"));
        assert_eq!(get(&s, "footprints.pre_image"), text("aa"));
        assert_eq!(get(&s, "footprints.post_image"), text("bb"));
        assert_eq!(get(&s, "footprints.action.status"), text("undone"));
        assert_eq!(get(&s, "footprints.action.kind"), text("file_write"));
        assert_eq!(get(&s, "gen_ai.conversation.id"), text("sess"));
        assert_eq!(
            get(&s, "footprints.reversible"),
            Some(json!({ "boolValue": true }))
        );
        // a child's parent span id is the span id its parent's own span carries
        let mut parent = Action::new("agent", "sess", Kind::Command, "x");
        parent.id = 1;
        assert_eq!(s["parentSpanId"], span(&parent)["spanId"]);
        assert_eq!(s["traceId"], span(&parent)["traceId"]);
        parent.session = "another".into();
        assert_ne!(s["traceId"], span(&parent)["traceId"]);
    }
}
