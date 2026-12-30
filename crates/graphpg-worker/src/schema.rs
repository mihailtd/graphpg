//! JSON Schema generator for `graphpg-worker.yaml`.

use serde_json::{json, Value};

fn duration_schema() -> Value {
    json!({
        "type": "string",
        "pattern": "^[0-9]+(ms|s|m|h|d)$",
        "description": "Duration string such as 500ms, 10s, 5m, 1h, or 7d."
    })
}

fn queue_schema() -> Value {
    let dur = duration_schema();
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "concurrency": { "type": "integer", "minimum": 1, "default": 4 },
            "timeout": dur,
            "max_attempts": { "type": "integer", "minimum": 1 },
            "retry": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "max_attempts": { "type": "integer", "minimum": 1, "default": 10 },
                    "backoff": dur,
                    "max_backoff": dur,
                    "jitter": { "type": "boolean", "default": true }
                }
            },
            "rate_limit": {
                "type": "object",
                "additionalProperties": false,
                "required": ["max", "per"],
                "properties": {
                    "max": { "type": "integer", "minimum": 1 },
                    "per": dur
                }
            },
            "batch_size": { "type": "integer", "minimum": 1 }
        }
    })
}

fn target_schema() -> Value {
    let dur = duration_schema();
    json!({
        "oneOf": [
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind", "queue", "url"],
                "properties": {
                    "kind": { "const": "http" },
                    "queue": { "type": "string" },
                    "url": { "type": "string", "pattern": "^https?://" },
                    "secret": { "type": "string" },
                    "headers": {
                        "type": "object",
                        "additionalProperties": { "type": "string" }
                    },
                    "timeout": dur,
                    "retry_4xx": { "type": "boolean", "default": false }
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind", "queue", "statement"],
                "properties": {
                    "kind": { "const": "sql" },
                    "queue": { "type": "string" },
                    "role": { "type": "string", "pattern": "^[a-zA-Z_][a-zA-Z0-9_]{0,62}$" },
                    "statement": { "type": "string", "minLength": 1 },
                    "statement_timeout": dur,
                    "pass_payload": { "type": "boolean", "default": false }
                }
            },
            {
                "type": "object",
                "description": "A function of a program that has graphpg-worker as a library.",
                "additionalProperties": false,
                "required": ["kind", "queue"],
                "properties": {
                    "kind": { "const": "rust" },
                    "queue": { "type": "string" }
                }
            },
            workflow_schema()
        ]
    })
}

fn workflow_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["kind", "queue", "steps"],
        "properties": {
            "kind": { "const": "workflow" },
            "queue": { "type": "string" },
            "description": { "type": "string" },
            "inputs": {
                "type": "array",
                "description": "What the payload of a run has.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["name"],
                    "properties": {
                        "name": { "type": "string", "minLength": 1 },
                        "type": { "type": "string", "enum": ["string", "number", "boolean", "json"], "default": "string" },
                        "required": { "type": "boolean", "default": false },
                        "default": {},
                        "description": { "type": "string" }
                    }
                }
            },
            "schedule": {
                "type": "object",
                "additionalProperties": false,
                "required": ["cron"],
                "properties": {
                    "cron": { "type": "string" },
                    "timezone": { "type": "string", "default": "UTC" },
                    "payload": {},
                    "catch_up": { "type": "string", "enum": ["latest", "none"], "default": "latest" }
                }
            },
            "on_change": {
                "type": "object",
                "description": "Runs the workflow for each row of a table that changes, with the change as its payload",
                "additionalProperties": false,
                "required": ["table"],
                "properties": {
                    "table": { "type": "string", "description": "`schema.table`, or `table`" },
                    "operations": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "type": "string", "enum": ["insert", "update", "delete"] },
                        "description": "Default: all"
                    },
                    "columns": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Updates count only when one of these columns changes"
                    }
                }
            },
            "steps": { "type": "array", "minItems": 1, "items": step_schema() },
            "keep_outputs": { "type": "boolean", "default": true },
            "layout": {
                "type": "object",
                "description": "Where the editor draws the steps.",
                "additionalProperties": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["x", "y"],
                    "properties": { "x": { "type": "number" }, "y": { "type": "number" } }
                }
            }
        }
    })
}

/// A step: `name`, `when` and the properties of its kind.
fn step_schema() -> Value {
    let dur = duration_schema();
    let jq = json!({ "type": "string", "description": "jq expression on {payload, steps, job}" });
    let template =
        json!({ "type": "string", "description": "Template such as `Hello {{ payload.name }}`" });
    let content =
        json!({ "type": "string", "enum": ["auto", "text", "base64"], "default": "auto" });
    let step = |kind: &str, required: &[&str], properties: Value| {
        let mut all = json!({
            "name": { "type": "string", "pattern": "^[a-zA-Z_][a-zA-Z0-9_]{0,62}$" },
            "kind": { "const": kind },
            "when": jq,
            "needs": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Steps that end before this one starts, such as `check` or its exit `check.yes`. The step above by default."
            }
        });
        if let (Value::Object(all), Value::Object(properties)) = (&mut all, properties) {
            all.extend(properties);
        }
        let required: Vec<&str> = ["name", "kind"].iter().chain(required).copied().collect();
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": required,
            "properties": all
        })
    };
    json!({ "oneOf": [
        step("parse", &["from", "format"], json!({ "from": jq, "format": format_schema() })),
        step("map", &["expression"], json!({ "expression": jq })),
        step("graphql", &["query"], json!({
            "endpoint": { "type": "string" },
            "query": { "type": "string" },
            "variables": jq
        })),
        step("if", &["condition"], json!({ "condition": jq })),
        step("http", &[], json!({
            "connection": { "type": "string", "description": "Name in worker.http, below whose address `url` is." },
            "link": { "type": "string", "description": "jq expression for the whole address, instead of `url`" },
            "response": content,
            "method": { "type": "string", "enum": ["GET", "POST", "PUT", "PATCH", "DELETE"], "default": "POST" },
            "url": { "type": "string" },
            "params": jq,
            "headers": { "type": "object", "additionalProperties": { "type": "string" } },
            "body": jq,
            "timeout": dur
        })),
        step("sql", &["statement"], json!({
            "statement": { "type": "string", "minLength": 1 },
            "params": jq,
            "role": { "type": "string", "pattern": "^[a-zA-Z_][a-zA-Z0-9_]{0,62}$" },
            "statement_timeout": dur,
            "rows": { "type": "boolean", "default": false }
        })),
        step("enqueue", &["target", "payloads"], json!({
            "target": { "type": "string" },
            "payloads": jq
        })),
        step("email", &["to", "subject"], json!({
            "connection": { "type": "string", "description": "Name in worker.smtp." },
            "to": jq,
            "cc": jq,
            "reply_to": jq,
            "subject": template,
            "text": template,
            "html": template,
            "attachments": jq
        })),
        step("s3", &["operation", "key"], json!({
            "connection": { "type": "string", "description": "Name in worker.s3." },
            "operation": { "type": "string", "enum": ["get", "put", "delete", "list", "presign", "presign_put", "export", "import"] },
            "key": jq,
            "content": jq,
            "as": content,
            "content_type": { "type": "string" },
            "expires": dur,
            "format": {
                "type": "string",
                "enum": ["csv", "jsonl", "parquet"],
                "description": "Of `export` and `import`; by the end of the key when missing."
            },
            "query": { "type": "string", "description": "The rows that `export` stores. `$1` is `params` (jsonb)." },
            "table": { "type": "string", "description": "Where `import` puts the rows, by the names of the columns." },
            "statement": { "type": "string", "description": "What `import` does with the rows instead: `$1` is a list of up to 1,000 of them (jsonb), `$2` is `params`." },
            "params": jq
        })),
        step("rust", &["function"], json!({
            "function": { "type": "string", "description": "A function of your own worker program." },
            "input": jq
        })),
        step("delay", &[], json!({ "for": dur, "until": jq })),
        step("wait", &["signal"], json!({ "signal": jq, "timeout": dur }))
    ] })
}

fn s3_sign_in_schema() -> Value {
    json!({
        "type": "object",
        "description": "Temporary keys from a security token service, instead of keys here.",
        "additionalProperties": false,
        "required": ["url", "oauth"],
        "properties": {
            "url": { "type": "string" },
            "role_arn": { "type": "string" },
            "as_user": {
                "type": "object",
                "description": "For steps with `run_as: user`: exchanges the token of the worker for one of the user.",
                "additionalProperties": false,
                "properties": {
                    "client_id": { "type": "string" },
                    "client_secret": { "type": "string" },
                    "scope": { "type": "string" },
                    "audience": { "type": "string" },
                    "subject_token_type": {
                        "type": "string",
                        "default": "urn:zitadel:params:oauth:token-type:user_id"
                    }
                }
            },
            "oauth": {
                "type": "object",
                "additionalProperties": false,
                "required": ["token_url", "client_id", "client_secret"],
                "properties": {
                    "token_url": { "type": "string" },
                    "client_id": { "type": "string" },
                    "client_secret": { "type": "string" },
                    "scope": { "type": "string" }
                }
            }
        }
    })
}

fn format_schema() -> Value {
    let text = json!({ "type": "string", "minLength": 1 });
    let format = |name: &str, required: &[&str], properties: Value| {
        let mut all = json!({ "type": { "const": name } });
        if let (Value::Object(all), Value::Object(properties)) = (&mut all, properties) {
            all.extend(properties);
        }
        let required: Vec<&str> = ["type"].iter().chain(required).copied().collect();
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": required,
            "properties": all
        })
    };
    json!({ "oneOf": [
        format("json", &[], json!({})),
        format("csv", &[], json!({
            "delimiter": { "type": "string", "minLength": 1, "maxLength": 1, "default": "," },
            "header": { "type": "boolean", "default": true }
        })),
        format("delimited", &["separators"], json!({
            "row_separator": text,
            "separators": { "type": "array", "minItems": 1, "items": text },
            "key_by_first": { "type": "boolean", "default": false }
        })),
        format("fixed_width", &["columns"], json!({
            "columns": { "type": "array", "minItems": 1, "items": {
                "type": "object",
                "additionalProperties": false,
                "required": ["name", "start", "length"],
                "properties": {
                    "name": { "type": "string" },
                    "start": { "type": "integer", "minimum": 1 },
                    "length": { "type": "integer", "minimum": 1 }
                }
            } }
        })),
        format("xml", &[], json!({ "lists": { "type": "array", "items": text } }))
    ] })
}

fn connections(description: &str, required: &[&str], properties: Value) -> Value {
    json!({
        "type": "object",
        "description": description,
        "additionalProperties": {
            "type": "object",
            "additionalProperties": false,
            "required": required,
            "properties": properties
        }
    })
}

fn worker_schema() -> Value {
    let dur = duration_schema();
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "role": { "type": "string", "enum": ["all", "board", "worker"], "default": "all" },
            "schema": { "type": "string", "pattern": "^[a-zA-Z_][a-zA-Z0-9_]{0,62}$", "default": "graphpg_worker" },
            "install": { "type": "string", "enum": ["auto", "manual"], "default": "auto" },
            "shutdown_grace": dur,
            "heartbeat_interval": dur,
            "missed_heartbeats": { "type": "integer", "minimum": 1, "default": 4 },
            "batch_size": { "type": "integer", "minimum": 1 },
            "poll_interval": dur,
            "unknown_target": { "type": "string", "enum": ["snooze", "abort"], "default": "snooze" },
            "unknown_target_snooze": dur,
            "pause_recheck_interval": dur,
            "retention": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "enabled": { "type": "boolean", "default": true },
                    "completed": dur,
                    "dead": dur,
                    "interval": dur
                }
            },
            "encryption": {
                "type": "object",
                "description": "Encrypts the payloads of jobs and the results of steps in the database.",
                "additionalProperties": false,
                "required": ["keys"],
                "properties": {
                    "keys": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "type": "string" },
                        "description": "32 bytes in base64 each. The first encrypts; all of them decrypt."
                    },
                    "seal": {
                        "type": "boolean",
                        "default": true,
                        "description": "false only decrypts what is there, to turn encryption off."
                    }
                }
            },
            "changes": {
                "type": "object",
                "additionalProperties": false,
                "description": "What `on_change` of workflows saves with a change.",
                "properties": {
                    "context": {
                        "type": "object",
                        "description": "The fields of `payload.context`, each with where its value comes from. Replaces the default ones: user, role, login, requestId, traceId and transactionId.",
                        "propertyNames": { "pattern": "^[a-zA-Z0-9_]+$" },
                        "additionalProperties": {
                            "type": "string",
                            "pattern": "^(user|role|login|request_id|trace_id|transaction_id|jwt\\..+|setting\\..+)$"
                        }
                    }
                }
            },
            "queues": {
                "type": "object",
                "additionalProperties": queue_schema()
            },
            "targets": {
                "type": "object",
                "additionalProperties": target_schema()
            },
            "graphql": {
                "type": "object",
                "description": "GraphQL APIs that `graphql` steps of workflows call.",
                "additionalProperties": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["url"],
                    "properties": {
                        "url": { "type": "string", "pattern": "^https?://" },
                        "headers": { "type": "object", "additionalProperties": { "type": "string" } },
                        "timeout": dur,
                        "schema": { "type": "string", "description": "File with the schema (SDL), for the editor." }
                    }
                }
            },
            "http": connections("HTTP APIs that `http` steps call.", &["url"], json!({
                "url": { "type": "string", "pattern": "^https?://" },
                "headers": { "type": "object", "additionalProperties": { "type": "string" } }
            })),
            "smtp": connections("Mail servers of `email` steps.", &["url", "from"], json!({
                "url": { "type": "string", "pattern": "^smtps?://" },
                "from": { "type": "string" }
            })),
            "s3": connections(
                "Buckets of `s3` steps.",
                &["endpoint"],
                json!({
                    "endpoint": { "type": "string", "pattern": "^https?://" },
                    "region": { "type": "string", "default": "us-east-1" },
                    "bucket": { "type": "string" },
                    "user_bucket": { "type": "string", "description": "A query for the bucket of the user, for steps with `run_as: user`." },
                    "sign_in": s3_sign_in_schema(),
                    "access_key_id": { "type": "string" },
                    "secret_access_key": { "type": "string" },
                    "path_style": { "type": "boolean", "default": true }
                })
            ),
            "schedules": {
                "type": "object",
                "additionalProperties": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["cron", "target"],
                    "properties": {
                        "cron": { "type": "string" },
                        "timezone": { "type": "string", "default": "UTC" },
                        "target": { "type": "string" },
                        "payload": {},
                        "catch_up": { "type": "string", "enum": ["latest", "none"], "default": "latest" }
                    }
                }
            }
        }
    })
}

fn board_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "enabled": { "type": "boolean" },
            "listen": { "type": "string", "default": "127.0.0.1:8081" },
            "public_url": { "type": "string" },
            "edit_workflows": {
                "type": "boolean",
                "default": true,
                "description": "Whether workflows can be made and changed in the UI."
            },
            "auth": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "password": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "username": { "type": "string" },
                            "password": { "type": "string" }
                        }
                    },
                    "oauth": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "issuer": { "type": "string" },
                            "client_id": { "type": "string" },
                            "client_secret": { "type": "string" },
                            "scopes": {
                                "type": "array",
                                "items": { "type": "string" },
                                "default": ["openid", "profile", "email"]
                            }
                        }
                    },
                    "session_secret": { "type": "string", "minLength": 32 },
                    "session_ttl": { "type": "string", "default": "12h" },
                    "bearer_token": { "type": "string" },
                    "trusted_header": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["name"],
                        "properties": {
                            "name": { "type": "string" },
                            "allowed_values": { "type": "array", "items": { "type": "string" } }
                        }
                    },
                    "oidc": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["issuer", "audience"],
                        "properties": {
                            "issuer": { "type": "string" },
                            "audience": {
                                "oneOf": [
                                    { "type": "string" },
                                    { "type": "array", "items": { "type": "string" }, "minItems": 1 }
                                ]
                            },
                            "jwks_uri": { "type": "string" },
                            "leeway_seconds": { "type": "integer", "minimum": 0, "default": 30 },
                            "required_claim": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["path", "contains"],
                                "properties": {
                                    "path": { "type": "string" },
                                    "contains": { "type": "string" }
                                }
                            }
                        }
                    }
                }
            }
        }
    })
}

fn telemetry_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "service_name": { "type": "string", "description": "`service.name` of what is exported (default: OTEL_SERVICE_NAME, else graphpg-worker)" },
            "traces": {
                "type": "object",
                "additionalProperties": false,
                "description": "One trace for each run of a job, with a span for each step",
                "properties": {
                    "sample_ratio": { "type": "number", "minimum": 0, "maximum": 1, "default": 1, "description": "Share of runs whose trace is recorded" },
                    "url": { "type": "string", "pattern": "^https?://.*\\{trace_id\\}", "description": "Where people look at a trace, with {trace_id} in it: the board links to it" }
                }
            },
            "otlp": {
                "type": "object",
                "additionalProperties": false,
                "description": "Push traces, metrics and logs over OTLP/HTTP (protobuf)",
                "properties": {
                    "endpoint": { "type": "string", "description": "Base URL, like http://localhost:4318: signals go to /v1/traces, /v1/metrics and /v1/logs (default: OTEL_EXPORTER_OTLP_ENDPOINT, else no export)" },
                    "headers": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Headers of every export request, like Authorization (use ${NAME} for credentials)" },
                    "traces": { "type": "boolean", "default": true },
                    "metrics": { "type": "boolean", "default": true },
                    "logs": { "type": "boolean", "default": true },
                    "interval": duration_schema()
                }
            },
            "logs": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "level": { "type": "string", "default": "info" },
                    "format": { "type": "string", "enum": ["text", "json"], "default": "text" },
                    "store": {
                        "type": "object",
                        "additionalProperties": false,
                        "description": "The copy of the logs in PostgreSQL that the board shows for all processes.",
                        "properties": {
                            "enabled": { "type": "boolean", "default": true },
                            "retention": duration_schema(),
                            "max_size_mb": { "type": "integer", "minimum": 10, "default": 500 }
                        }
                    }
                }
            },
            "metrics": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "enabled": { "type": "boolean", "default": true },
                    "path": { "type": "string", "pattern": "^/", "default": "/metrics" }
                }
            }
        }
    })
}

/// Returns a JSON Schema (Draft 2020-12) describing `graphpg-worker` YAML configuration.
pub fn config_json_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://graphpg.com/schemas/graphpg-worker.schema.json",
        "title": "graphpg-worker configuration",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "database": {
                "type": "object",
                "additionalProperties": false,
                "description": "Connection string must come from DATABASE_URL environment variable.",
                "properties": {
                    "pool_size": { "type": "integer", "minimum": 1, "default": 20 }
                }
            },
            "worker": worker_schema(),
            "board": board_schema(),
            "telemetry": telemetry_schema()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_json_schema() {
        let schema = config_json_schema();
        assert_eq!(
            schema["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        assert!(schema["properties"]["worker"]["properties"]["retention"].is_object());
        assert!(
            schema["properties"]["board"]["properties"]["auth"]["properties"]["oidc"].is_object()
        );
    }
}
