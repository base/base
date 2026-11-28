//! The JSON-RPC envelope as jsonrpsee 0.26 serves it for base-consensus: which bodies are calls,
//! notifications, invalid requests or parse errors, how batches are answered, and how params
//! are decoded. The serde types are copied from `jsonrpsee-types` so that what parses, and the
//! error text when it does not, is the same byte for byte.

use std::borrow::Cow;

use serde::{
    Deserialize, Deserializer,
    de::{self, Unexpected, Visitor},
};
use serde_json::value::RawValue;

/// jsonrpsee's default request and response size limit, which base-consensus keeps.
pub(super) const MAX_SIZE: usize = 10 * 1024 * 1024;

pub(super) const PARSE_ERROR: i32 = -32700;
pub(super) const INVALID_REQUEST: i32 = -32600;
pub(super) const METHOD_NOT_FOUND: i32 = -32601;
pub(super) const INVALID_PARAMS: i32 = -32602;
pub(super) const INTERNAL_ERROR: i32 = -32603;
const OVERSIZED_REQUEST: i32 = -32007;
const OVERSIZED_RESPONSE: i32 = -32008;
const TOO_BIG_BATCH_RESPONSE: i32 = -32011;

/// A JSON-RPC error object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RpcError {
    /// The code.
    pub(super) code: i32,
    /// The message.
    pub(super) message: Cow<'static, str>,
    /// The `data` member as raw JSON, when present.
    pub(super) data: Option<String>,
}

impl RpcError {
    /// An error with jsonrpsee's standard message for `code`.
    pub(super) const fn code(code: i32) -> Self {
        let message = match code {
            PARSE_ERROR => "Parse error",
            INVALID_REQUEST => "Invalid request",
            METHOD_NOT_FOUND => "Method not found",
            INVALID_PARAMS => "Invalid params",
            INTERNAL_ERROR => "Internal error",
            _ => "Server error",
        };
        Self { code, message: Cow::Borrowed(message), data: None }
    }

    /// An error with its own message and no data.
    pub(super) fn new(code: i32, message: impl Into<Cow<'static, str>>) -> Self {
        Self { code, message: message.into(), data: None }
    }

    /// jsonrpsee's invalid params error, with the cause as a JSON string in `data`.
    pub(super) fn invalid_params(cause: impl ToString) -> Self {
        Self { data: Some(json_string(&cause.to_string())), ..Self::code(INVALID_PARAMS) }
    }

    fn limit(code: i32, message: &'static str) -> Self {
        Self { code, message: Cow::Borrowed(message), data: Some(json_string(&format!("Exceeded max limit of {MAX_SIZE}"))) }
    }

    /// The error object as JSON: `{"code":..,"message":..[,"data":..]}`.
    pub(super) fn to_json(&self) -> String {
        let mut out = format!(r#"{{"code":{},"message":{}"#, self.code, json_string(&self.message));
        if let Some(data) = &self.data {
            out.push_str(r#","data":"#);
            out.push_str(data);
        }
        out.push('}');
        out
    }
}

/// `text` as a JSON string.
pub(super) fn json_string(text: &str) -> String {
    serde_json::to_string(text).expect("strings serialize")
}

/// The `"jsonrpc":"2.0"` member (jsonrpsee-types `TwoPointZero`).
#[derive(Debug, Clone, Copy)]
pub(super) struct TwoPointZero;

struct TwoPointZeroVisitor;

impl Visitor<'_> for TwoPointZeroVisitor {
    type Value = TwoPointZero;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(r#"a string "2.0""#)
    }

    fn visit_str<E: de::Error>(self, s: &str) -> Result<Self::Value, E> {
        match s {
            "2.0" => Ok(TwoPointZero),
            _ => Err(de::Error::invalid_value(Unexpected::Str(s), &self)),
        }
    }
}

impl<'de> Deserialize<'de> for TwoPointZero {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(TwoPointZeroVisitor)
    }
}

/// A request id (jsonrpsee-types `Id`): null, a u64 or a string. Anything else is not an id,
/// so an object carrying it is read as a notification.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(untagged)]
pub(super) enum Id<'a> {
    /// `null`.
    Null,
    /// A number that fits a u64.
    Number(u64),
    /// A string.
    #[serde(borrow)]
    Str(Cow<'a, str>),
}

impl Id<'_> {
    /// The id as JSON.
    pub(super) fn to_json(&self) -> String {
        match self {
            Self::Null => "null".into(),
            Self::Number(number) => number.to_string(),
            Self::Str(text) => json_string(text),
        }
    }
}

/// A call (jsonrpsee-types `Request`).
#[derive(Debug, Deserialize)]
pub(super) struct Request<'a> {
    #[allow(dead_code)]
    jsonrpc: TwoPointZero,
    /// The id.
    #[serde(borrow)]
    pub(super) id: Id<'a>,
    /// The method.
    #[serde(borrow)]
    pub(super) method: Cow<'a, str>,
    /// The params, as sent; `null` reads as absent.
    #[serde(borrow)]
    pub(super) params: Option<Cow<'a, RawValue>>,
}

/// A notification (jsonrpsee-types `Notification` with raw params): a call without an id.
#[derive(Debug, Deserialize)]
struct Notification<'a> {
    #[allow(dead_code)]
    jsonrpc: TwoPointZero,
    #[allow(dead_code)]
    #[serde(borrow)]
    method: Cow<'a, str>,
    #[allow(dead_code)]
    params: Option<Cow<'a, RawValue>>,
}

/// What an invalid request still yields: its id (jsonrpsee-types `InvalidRequest`).
#[derive(Debug, Deserialize)]
struct InvalidRequest<'a> {
    #[serde(borrow)]
    id: Id<'a>,
}

/// The params of a call (jsonrpsee-types `Params`): the raw JSON, trimmed.
#[derive(Debug, Clone, Copy)]
pub(super) struct Params<'a>(pub Option<&'a str>);

impl<'a> Params<'a> {
    /// The params of `raw`.
    pub(super) fn new(raw: Option<&'a str>) -> Self {
        Self(raw.map(str::trim))
    }

    /// Whether the params are named (a JSON object).
    pub(super) fn is_object(&self) -> bool {
        self.0.is_some_and(|json| json.starts_with('{'))
    }

    /// Decodes named params into `T`, as jsonrpsee's generated `ParamsObject` does.
    pub(super) fn parse<T: Deserialize<'a>>(&self) -> Result<T, RpcError> {
        serde_json::from_str(self.0.unwrap_or("null")).map_err(RpcError::invalid_params)
    }

    /// The positional params.
    pub(super) fn sequence(&self) -> ParamsSequence<'a> {
        match self.0 {
            Some("[]") | None => ParamsSequence(""),
            Some(json) => ParamsSequence(json),
        }
    }
}

/// Positional params read one at a time (jsonrpsee-types `ParamsSequence`). Like jsonrpsee, it
/// never checks for params left over.
#[derive(Debug, Clone, Copy)]
pub(super) struct ParamsSequence<'a>(&'a str);

impl<'a> ParamsSequence<'a> {
    /// The next param, or jsonrpsee's error when it is missing or does not decode.
    pub(super) fn next<T: Deserialize<'a>>(&mut self) -> Result<T, RpcError> {
        let mut json = self.0;
        match json.as_bytes().first() {
            None => return Err(RpcError::invalid_params("No more params")),
            Some(b']') => {
                self.0 = "";
                return Err(RpcError::invalid_params("No more params"));
            }
            Some(b'[' | b',') => json = &json[1..],
            Some(_) => {
                return Err(RpcError::invalid_params(format!(
                    "Invalid params. Expected one of '[', ']' or ',' but found {json:?}"
                )));
            }
        }
        let mut values = serde_json::Deserializer::from_str(json).into_iter::<T>();
        match values.next() {
            None => Err(RpcError::invalid_params("No more params")),
            Some(Ok(value)) => {
                self.0 = json[values.byte_offset()..].trim_start();
                Ok(value)
            }
            Some(Err(error)) => {
                self.0 = "";
                Err(RpcError::invalid_params(error))
            }
        }
    }
}

/// Serves calls.
pub(super) trait Service {
    /// The result of `method` as JSON, or its error (-32601 for a method it does not have).
    fn call(&self, method: &str, params: Params<'_>) -> Result<String, RpcError>;
}

/// The response to a call: `{"jsonrpc":"2.0","id":..,"result"|"error":..}`, replaced by
/// jsonrpsee's oversized response error past [`MAX_SIZE`].
pub(super) fn response(id: &Id<'_>, result: Result<String, RpcError>) -> String {
    let id = id.to_json();
    let body = match &result {
        Ok(result) => format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#),
        Err(error) => error_response(&id, error),
    };
    if body.len() > MAX_SIZE {
        return error_response(&id, &RpcError::limit(OVERSIZED_RESPONSE, "Response is too big"));
    }
    body
}

fn error_response(id: &str, error: &RpcError) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":{id},"error":{}}}"#, error.to_json())
}

/// The body jsonrpsee answers an oversized request with (HTTP 413).
pub(super) fn too_large() -> String {
    error_response("null", &RpcError::limit(OVERSIZED_REQUEST, "Request is too big"))
}

/// The body jsonrpsee answers a malformed body with (HTTP 400) or a failed body read with
/// (HTTP 500).
pub(super) fn null_id_error(code: i32) -> String {
    error_response("null", &RpcError::code(code))
}

/// Answers a JSON-RPC body that starts with `{` (`single`) or `[`, as jsonrpsee's
/// `handle_rpc_call` does. A notification, or a batch of only notifications, is answered with
/// `null`.
pub(super) fn handle(service: &dyn Service, body: &[u8], single: bool) -> String {
    if single {
        if let Ok(request) = serde_json::from_slice::<Request<'_>>(body) {
            return call(service, &request);
        }
        if serde_json::from_slice::<Notification<'_>>(body).is_ok() {
            return "null".into();
        }
        return match serde_json::from_slice::<InvalidRequest<'_>>(body) {
            Ok(invalid) => error_response(&invalid.id.to_json(), &RpcError::code(INVALID_REQUEST)),
            Err(_) => null_id_error(PARSE_ERROR),
        };
    }
    let Ok(entries) = serde_json::from_slice::<Vec<&RawValue>>(body) else {
        return null_id_error(PARSE_ERROR);
    };
    let mut out = String::from("[");
    let mut notified = false;
    for entry in entries {
        let reply = if let Ok(request) = serde_json::from_str::<Request<'_>>(entry.get()) {
            call(service, &request)
        } else if serde_json::from_str::<Notification<'_>>(entry.get()).is_ok() {
            notified = true;
            continue;
        } else {
            let id = serde_json::from_str::<InvalidRequest<'_>>(entry.get()).map_or(Id::Null, |invalid| invalid.id);
            error_response(&id.to_json(), &RpcError::code(INVALID_REQUEST))
        };
        if out.len() + reply.len() + 1 > MAX_SIZE {
            return error_response("null", &RpcError::limit(TOO_BIG_BATCH_RESPONSE, "The batch response was too large"));
        }
        out.push_str(&reply);
        out.push(',');
    }
    if out.len() == 1 {
        // An empty batch is an invalid request, unless it held notifications.
        return if notified { "null".into() } else { null_id_error(INVALID_REQUEST) };
    }
    out.pop();
    out.push(']');
    out
}

fn call(service: &dyn Service, request: &Request<'_>) -> String {
    let params = Params::new(request.params.as_deref().map(RawValue::get));
    response(&request.id, service.call(&request.method, params))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Echoes `method`'s first positional param, fails `fail`, and knows no other method.
    struct Echo;

    impl Service for Echo {
        fn call(&self, method: &str, params: Params<'_>) -> Result<String, RpcError> {
            match method {
                "echo" => params.sequence().next::<u64>().map(|n| n.to_string()),
                "fail" => Err(RpcError::new(-32000, "boom")),
                _ => Err(RpcError::code(METHOD_NOT_FOUND)),
            }
        }
    }

    fn handle_text(body: &str) -> String {
        let trimmed = body.trim_start();
        handle(&Echo, trimmed.as_bytes(), trimmed.starts_with('{'))
    }

    /// Expected bodies are jsonrpsee 0.26's, as base-consensus answers them.
    #[test]
    fn envelopes_match_jsonrpsee() {
        let cases = [
            // A call echoes its id; a string id keeps its escapes.
            (r#"{"jsonrpc":"2.0","id":7,"method":"echo","params":[5]}"#, r#"{"jsonrpc":"2.0","id":7,"result":5}"#),
            (r#"{"jsonrpc":"2.0","id":"a\"b","method":"fail"}"#, r#"{"jsonrpc":"2.0","id":"a\"b","error":{"code":-32000,"message":"boom"}}"#),
            // An id that is not null, a u64 or a string makes the object a notification.
            (r#"{"jsonrpc":"2.0","id":-1,"method":"echo"}"#, "null"),
            (r#"{"jsonrpc":"2.0","id":1.5,"method":"echo"}"#, "null"),
            (r#"{"jsonrpc":"2.0","method":"nope"}"#, "null"),
            // Wrong version, missing method, or a duplicate member: invalid request with the id.
            (r#"{"jsonrpc":"1.0","id":3,"method":"echo"}"#, r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32600,"message":"Invalid request"}}"#),
            (r#"{"jsonrpc":"2.0","id":"x"}"#, r#"{"jsonrpc":"2.0","id":"x","error":{"code":-32600,"message":"Invalid request"}}"#),
            (r#"{"jsonrpc":"2.0","id":4,"method":"echo","method":"echo"}"#, r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32600,"message":"Invalid request"}}"#),
            // No usable id, or not JSON at all: parse error.
            // A duplicate id fails the call, but a notification ignores unknown members.
            (r#"{"jsonrpc":"2.0","id":4,"id":5,"method":"echo"}"#, "null"),
            (r#"{"jsonrpc":"2.0","id":1,"method":"echo"} x"#, r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}"#),
            ("{}", r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}"#),
            // Batches: empty, only notifications, mixed with invalid entries.
            ("[]", r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Invalid request"}}"#),
            (r#"[{"jsonrpc":"2.0","method":"echo"}]"#, "null"),
            (r#"[1,{"jsonrpc":"2.0","id":2,"method":"echo","params":[9]},{"jsonrpc":"2.0","method":"x"},{"id":"q"}]"#,
             r#"[{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Invalid request"}},{"jsonrpc":"2.0","id":2,"result":9},{"jsonrpc":"2.0","id":"q","error":{"code":-32600,"message":"Invalid request"}}]"#),
            ("[1,", r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}"#),
        ];
        for (body, expected) in cases {
            assert_eq!(handle_text(body), expected, "{body}");
        }
    }

    #[test]
    fn params_errors_match_jsonrpsee() {
        let call = |params: &str| handle_text(&format!(r#"{{"jsonrpc":"2.0","id":1,"method":"echo","params":{params}}}"#));
        let err = |data: &str| format!(r#"{{"jsonrpc":"2.0","id":1,"error":{{"code":-32602,"message":"Invalid params","data":{data}}}}}"#);
        assert_eq!(call("[]"), err(r#""No more params""#));
        assert_eq!(call("null"), err(r#""No more params""#));
        assert_eq!(call(r#"["x"]"#), err(r#""invalid type: string \"x\", expected u64 at line 1 column 3""#));
        assert_eq!(call(r#""x""#), err(r#""Invalid params. Expected one of '[', ']' or ',' but found \"\\\"x\\\"\"""#));
        // Extra params are ignored, as jsonrpsee ignores them.
        assert_eq!(call("[ 1 , 2, 3]"), r#"{"jsonrpc":"2.0","id":1,"result":1}"#);
    }
}
