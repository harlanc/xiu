use super::define::Amf0ValueType;
use indexmap::IndexMap;

pub fn amf0_to_json(val: Amf0ValueType) -> Option<serde_json::Value> {
    match val {
        Amf0ValueType::Number(n) => serde_json::Number::from_f64(n).map(serde_json::Value::Number),
        Amf0ValueType::Boolean(b) => Some(serde_json::Value::Bool(b)),
        Amf0ValueType::UTF8String(s) | Amf0ValueType::LongUTF8String(s) => {
            Some(serde_json::Value::String(s))
        }
        Amf0ValueType::Null | Amf0ValueType::Undefined => Some(serde_json::Value::Null),
        Amf0ValueType::Object(map) | Amf0ValueType::EcmaArray(map) => {
            let mut obj = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                if let Some(jv) = amf0_to_json(v) {
                    obj.insert(k, jv);
                }
            }
            Some(serde_json::Value::Object(obj))
        }
        Amf0ValueType::StrictArray(arr) => Some(serde_json::Value::Array(
            arr.into_iter().filter_map(amf0_to_json).collect(),
        )),
        Amf0ValueType::END => None,
    }
}

pub fn json_to_amf0(val: &serde_json::Value) -> Option<Amf0ValueType> {
    match val {
        serde_json::Value::Null => Some(Amf0ValueType::Null),
        serde_json::Value::Bool(b) => Some(Amf0ValueType::Boolean(*b)),
        serde_json::Value::Number(n) => n.as_f64().map(Amf0ValueType::Number),
        serde_json::Value::String(s) => Some(Amf0ValueType::UTF8String(s.clone())),
        serde_json::Value::Object(map) => {
            let mut obj = IndexMap::with_capacity(map.len());
            for (k, v) in map {
                if let Some(av) = json_to_amf0(v) {
                    obj.insert(k.clone(), av);
                }
            }
            Some(Amf0ValueType::Object(obj))
        }
        serde_json::Value::Array(arr) => Some(Amf0ValueType::StrictArray(
            arr.iter().filter_map(json_to_amf0).collect(),
        )),
    }
}
