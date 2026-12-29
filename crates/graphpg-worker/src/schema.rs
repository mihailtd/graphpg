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
            }
        ]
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
            "batch_size": { "type": "integer", "minimum": 1, "default": 20 },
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
            "queues": {
                "type": "object",
                "additionalProperties": queue_schema()
            },
            "targets": {
                "type": "object",
                "additionalProperties": target_schema()
            },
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
            "logs": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "level": { "type": "string", "default": "info" },
                    "format": { "type": "string", "enum": ["text", "json"], "default": "text" }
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
