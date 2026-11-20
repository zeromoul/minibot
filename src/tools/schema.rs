//! 最小 JSON Schema 校验器（task-2）。
//! 覆盖子集：type / required / enum / minLength/maxLength / minimum/maximum /
//! minItems/maxItems / items / properties 递归。不引第三方依赖；
//! $ref / allOf / oneOf / additionalProperties 不校验（MCP inputSchema 兼容子集）。
use serde_json::Value;

/// 校验 instance 是否满足 schema；失败返回人读错误（首个违规点）。
pub fn validate(instance: &Value, schema: &Value) -> Result<(), String> {
    let Some(schema) = schema.as_object() else {
        return Ok(());
    };
    if let Some(t) = schema.get("type").and_then(Value::as_str)
        && !type_matches(instance, t)
    {
        return Err(format!("类型应为 {t}，实际 {}", type_name(instance)));
    }
    if let Some(en) = schema.get("enum").and_then(Value::as_array)
        && !en.contains(instance)
    {
        return Err(format!("值不在 enum 内: {en:?}"));
    }
    match instance {
        Value::String(s) => {
            if let Some(mn) = schema.get("minLength").and_then(Value::as_u64)
                && (s.chars().count() as u64) < mn
            {
                return Err(format!("minLength={mn}"));
            }
            if let Some(mx) = schema.get("maxLength").and_then(Value::as_u64)
                && (s.chars().count() as u64) > mx
            {
                return Err(format!("maxLength={mx}"));
            }
        }
        Value::Number(n) => {
            let f = n.as_f64().unwrap_or(0.0);
            if let Some(mn) = schema.get("minimum").and_then(Value::as_f64)
                && f < mn
            {
                return Err(format!("minimum={mn}"));
            }
            if let Some(mx) = schema.get("maximum").and_then(Value::as_f64)
                && f > mx
            {
                return Err(format!("maximum={mx}"));
            }
        }
        Value::Array(items) => {
            if let Some(mn) = schema.get("minItems").and_then(Value::as_u64)
                && (items.len() as u64) < mn
            {
                return Err(format!("minItems={mn}"));
            }
            if let Some(mx) = schema.get("maxItems").and_then(Value::as_u64)
                && (items.len() as u64) > mx
            {
                return Err(format!("maxItems={mx}"));
            }
            if let Some(is) = schema.get("items") {
                for (i, it) in items.iter().enumerate() {
                    validate(it, is).map_err(|e| format!("items[{i}]: {e}"))?;
                }
            }
        }
        Value::Object(obj) => {
            if let Some(req) = schema.get("required").and_then(Value::as_array) {
                for r in req {
                    if let Some(k) = r.as_str()
                        && !obj.contains_key(k)
                    {
                        return Err(format!("缺少必填字段 {k:?}"));
                    }
                }
            }
            if let Some(props) = schema.get("properties").and_then(Value::as_object) {
                for (k, v) in obj {
                    if let Some(ps) = props.get(k) {
                        validate(v, ps).map_err(|e| format!("字段 {k:?}: {e}"))?;
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn type_matches(v: &Value, t: &str) -> bool {
    match t {
        "string" => v.is_string(),
        "number" => v.is_number(),
        "integer" => {
            v.is_i64() || v.is_u64() || v.as_f64().map(|f| f.fract() == 0.0).unwrap_or(false)
        }
        "boolean" => v.is_boolean(),
        "object" => v.is_object(),
        "array" => v.is_array(),
        "null" => v.is_null(),
        _ => true,
    }
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn object_required_and_types() {
        let schema = json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "minLength": 1},
                "top_k": {"type": "integer", "minimum": 1, "maximum": 8},
                "tags": {"type": "array", "items": {"type": "string"}, "maxItems": 3},
                "kind": {"type": "string", "enum": ["fact", "pref"]}
            },
            "required": ["query"]
        });
        assert!(
            validate(
                &json!({"query": "你好", "top_k": 3, "tags": ["a"], "kind": "fact"}),
                &schema
            )
            .is_ok()
        );
        assert!(validate(&json!({"top_k": 3}), &schema).is_err()); // 缺 query
        assert!(validate(&json!({"query": ""}), &schema).is_err()); // minLength
        assert!(validate(&json!({"query": "x", "top_k": 9}), &schema).is_err()); // maximum
        assert!(validate(&json!({"query": "x", "top_k": 1.5}), &schema).is_err()); // 非 integer
        assert!(validate(&json!({"query": "x", "tags": [1]}), &schema).is_err()); // items 类型
        assert!(validate(&json!({"query": "x", "kind": "job"}), &schema).is_err()); // enum
    }
}
