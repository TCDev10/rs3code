use serde_json::{json, Value};

pub enum Out {
    Text(String),
    Close,
}

/// Request ids are echoed back exactly as received (numbers stay numbers).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ReqId(pub String);

impl ReqId {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.0).unwrap_or(Value::Null)
    }
}

pub fn success(id: &ReqId, value: Value) -> Out {
    Out::Text(
        json!({ "_tag": "Exit", "requestId": id.json(), "exit": { "_tag": "Success", "value": value } })
            .to_string(),
    )
}

pub fn chunk(id: &ReqId, values: Vec<Value>) -> Out {
    Out::Text(json!({ "_tag": "Chunk", "requestId": id.json(), "values": values }).to_string())
}

pub fn defect(id: &ReqId, message: String) -> Out {
    Out::Text(
        json!({
            "_tag": "Exit",
            "requestId": id.json(),
            "exit": { "_tag": "Failure", "cause": [{ "_tag": "Die", "defect": message }] }
        })
        .to_string(),
    )
}
