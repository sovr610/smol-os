// SPDX-License-Identifier: GPL-3.0-or-later
//! The versions of MCP that TermOS's server speaks.
//!
//! Up to 2025-11-25 a client opens the connection with `initialize`. From
//! 2026-07-28 on there is no opening: each request says its version, who asks
//! and what they can take, and each result says of what kind it is. Both can
//! come on one connection, so every request is looked at by itself.

use serde_json::{Map, Value, json};

/// Versions that open with `initialize`, newest first.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// Versions whose requests say everything themselves, newest first.
pub const STATELESS_VERSIONS: &[&str] = &["2026-07-28"];

/// The extension for results that are fetched later.
pub(super) const TASKS: &str = "io.modelcontextprotocol/tasks";
const VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT: &str = "io.modelcontextprotocol/clientInfo";
const CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER: &str = "io.modelcontextprotocol/serverInfo";
pub(super) const SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";

pub(super) const PARSE_ERROR: i64 = -32700;
pub(super) const INVALID_REQUEST: i64 = -32600;
pub(super) const METHOD_NOT_FOUND: i64 = -32601;
pub(super) const INVALID_PARAMS: i64 = -32602;
const MISSING_CAPABILITY: i64 = -32021;
const UNSUPPORTED_VERSION: i64 = -32022;

/// How long a client may use the list of tools without asking again: the
/// settings that decide it are read when the server starts.
const FRESH_MS: u64 = 5 * 60 * 1000;

/// An error of the protocol, not of a tool.
#[derive(Debug, PartialEq)]
pub(super) struct Fault {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl Fault {
    pub(super) fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// The client asks for something about tasks without saying that it
    /// knows them.
    pub(super) fn needs_tasks() -> Self {
        Self {
            code: MISSING_CAPABILITY,
            message: "this needs the tasks extension among the client's capabilities".into(),
            data: Some(json!({ "requiredCapabilities": { "extensions": { TASKS: {} } } })),
        }
    }

    fn unsupported(version: &str) -> Self {
        let all: Vec<&str> = [STATELESS_VERSIONS, PROTOCOL_VERSIONS].concat();
        Self {
            code: UNSUPPORTED_VERSION,
            message: format!("this server does not speak version {version:?} of MCP"),
            data: Some(json!({ "supported": all, "requested": version })),
        }
    }
}

/// What a request says about itself.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Asked {
    /// It is of a version without an opening.
    pub(super) stateless: bool,
    /// The client can fetch a result later.
    pub(super) tasks: bool,
    pub(super) client: Option<String>,
}

impl Asked {
    pub(super) fn of(method: &str, params: &Value) -> Result<Self, Fault> {
        let meta = |key| params.get("_meta").and_then(|m| m.get(key));
        let missing = |key| Fault::new(INVALID_PARAMS, format!("`_meta` needs `{key}`"));
        // Only the newer versions have this one.
        let discovers = method == "server/discover";
        let version = match meta(VERSION) {
            None if discovers => return Err(missing(VERSION)),
            None => return Ok(Self::default()),
            Some(v) => v.as_str().ok_or_else(|| missing(VERSION))?,
        };
        if !STATELESS_VERSIONS.contains(&version) {
            // A client can choose any version of those it was told.
            return if PROTOCOL_VERSIONS.contains(&version) && !discovers {
                Ok(Self::default())
            } else {
                Err(Fault::unsupported(version))
            };
        }
        let can = meta(CAPABILITIES)
            .and_then(Value::as_object)
            .ok_or_else(|| missing(CAPABILITIES))?;
        let extensions = can.get("extensions").and_then(Value::as_object);
        let client = meta(CLIENT).and_then(|c| c.get("name"));
        Ok(Self {
            stateless: true,
            tasks: extensions.is_some_and(|e| e.contains_key(TASKS)),
            client: client.and_then(Value::as_str).map(str::to_owned),
        })
    }
}

fn server_info() -> Value {
    json!({ "name": "termos", "version": env!("CARGO_PKG_VERSION") })
}

/// The answer to `initialize`.
pub(super) fn initialized(params: &Value, instructions: &str) -> Value {
    let asked = params.get("protocolVersion").and_then(Value::as_str);
    let version = asked
        .filter(|v| PROTOCOL_VERSIONS.contains(v))
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": server_info(),
        "instructions": instructions,
    })
}

/// The answer to `server/discover`.
pub(super) fn discovered(instructions: &str) -> Value {
    json!({
        "supportedVersions": STATELESS_VERSIONS,
        "capabilities": { "tools": {}, "extensions": { TASKS: {} } },
        "instructions": instructions,
        "ttlMs": FRESH_MS,
        "cacheScope": "private",
    })
}

/// The answer to `tools/list`.
pub(super) fn listed(tools: &[Value], stateless: bool) -> Value {
    let mut list = json!({ "tools": tools });
    if stateless {
        list["ttlMs"] = Value::from(FRESH_MS);
        // The user's settings hide tools.
        list["cacheScope"] = Value::from("private");
    }
    list
}

/// What a request gets: with what each result of the newer versions says of
/// itself.
pub(super) fn response(id: &Value, stateless: bool, result: Result<Value, Fault>) -> Value {
    match result {
        Ok(mut result) => {
            if stateless && let Value::Object(r) = &mut result {
                r.entry("resultType").or_insert_with(|| "complete".into());
                let meta = r
                    .entry("_meta")
                    .or_insert_with(|| Value::Object(Map::new()));
                meta[SERVER] = server_info();
            }
            json!({ "jsonrpc": "2.0", "id": id, "result": result })
        }
        Err(f) => {
            let mut error = json!({ "code": f.code, "message": f.message });
            if let Some(data) = f.data {
                error["data"] = data;
            }
            json!({ "jsonrpc": "2.0", "id": id, "error": error })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(method: &str, meta: &Value) -> Result<Asked, i64> {
        Asked::of(method, &json!({ "_meta": meta })).map_err(|f| f.code)
    }

    #[test]
    fn a_request_says_its_version_or_is_of_an_older_one() {
        let old = Ok(Asked::default());
        assert_eq!(asked("tools/list", &json!({})), old);
        // Codex adds its own there, also in older versions.
        let own = json!({ "threadId": "t1", "progressToken": 3 });
        assert_eq!(asked("tools/call", &own), old);
        assert_eq!(Asked::of("tools/list", &Value::Null), Ok(Asked::default()));
        assert_eq!(asked("tools/list", &json!({ VERSION: "2025-11-25" })), old);

        let full = json!({
            VERSION: "2026-07-28",
            CLIENT: { "name": "claude-code", "version": "9" },
            CAPABILITIES: { "extensions": { TASKS: {} } },
        });
        let new = Asked {
            stateless: true,
            tasks: true,
            client: Some("claude-code".into()),
        };
        assert_eq!(asked("server/discover", &full), Ok(new));
        let plain = json!({ VERSION: "2026-07-28", CAPABILITIES: {} });
        let got = asked("tools/call", &plain).expect("a request");
        assert!(got.stateless && !got.tasks && got.client.is_none());
    }

    #[test]
    fn what_is_missing_is_refused() {
        for meta in [
            json!({}),
            json!({ VERSION: 7, CAPABILITIES: {} }),
            json!({ VERSION: "2026-07-28" }),
            json!({ VERSION: "2026-07-28", CAPABILITIES: "all" }),
        ] {
            let got = asked("server/discover", &meta);
            assert_eq!(got, Err(INVALID_PARAMS), "{meta}");
        }
        let future = json!({ "_meta": { VERSION: "2030-01-01", CAPABILITIES: {} } });
        let fault = Asked::of("tools/list", &future).expect_err("unknown");
        let said = response(&json!(1), false, Err(fault));
        assert_eq!(said["error"]["code"], UNSUPPORTED_VERSION);
        let data = &said["error"]["data"];
        assert_eq!(data["requested"], "2030-01-01");
        assert_eq!(data["supported"][0], "2026-07-28");
        assert_eq!(data["supported"][1], "2025-11-25");
        // Which version to go on with is not asked in an older one.
        let old = json!({ VERSION: "2025-11-25", CAPABILITIES: {} });
        assert_eq!(asked("server/discover", &old), Err(UNSUPPORTED_VERSION));
    }

    #[test]
    fn results_say_their_kind_only_where_the_version_has_that() {
        let old = response(&json!(1), false, Ok(json!({ "tools": [] })));
        assert_eq!(old["result"], json!({ "tools": [] }));
        let new = response(&json!("a"), true, Ok(json!({ "tools": [] })));
        assert_eq!(new["result"]["resultType"], "complete");
        assert_eq!(new["result"]["_meta"][SERVER]["name"], "termos");
        let task = json!({ "resultType": "task", "_meta": { SUBSCRIPTION: 1 } });
        let new = response(&json!("a"), true, Ok(task));
        assert_eq!(new["result"]["resultType"], "task");
        assert_eq!(new["result"]["_meta"][SUBSCRIPTION], 1);
    }
}
