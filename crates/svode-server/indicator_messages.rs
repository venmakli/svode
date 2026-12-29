const FIELDS: &[&str] = &[
    "icon",
    "open",
    "settings",
    "stop",
    "cancel",
    "confirm",
    "retry",
    "close",
    "ok",
    "checking",
    "unknown",
    "stopped",
    "unsupported",
    "switching",
    "waiting",
    "stopping",
    "running",
    "agents",
    "routines",
    "terminals",
    "other",
    "active",
    "on_demand",
    "permanent",
    "connected",
    "idle",
    "reading",
    "recovery",
    "login",
    "no_login",
    "without_login",
    "unconfirmed",
    "agent",
    "computer",
    "changed",
    "warning",
    "keep_service",
    "restart",
    "empty",
    "question",
    "replaced",
    "stopped_notice",
    "stopping_notice",
    "outcome_unknown",
    "protected",
    "unavailable",
    "open_failed",
    "dialog_failed",
];

use std::fmt::Write;
use std::path::PathBuf;

pub fn generate() {
    let mut source = String::from("#[derive(serde::Serialize)] pub(super) struct Labels {\n");
    for field in FIELDS {
        writeln!(source, "pub {field}: &'static str,").unwrap();
    }
    source.push_str("}\n");
    for locale in ["en", "ru"] {
        let path = format!("../../apps/desktop/messages/{locale}.json");
        println!("cargo:rerun-if-changed={path}");
        let messages = std::fs::read(&path).unwrap();
        let messages: serde_json::Value = serde_json::from_slice(&messages).unwrap();
        writeln!(
            source,
            "pub(super) static {}: Labels = Labels {{",
            locale.to_uppercase()
        )
        .unwrap();
        for &field in FIELDS {
            let key = format!("server_indicator_{field}");
            let value = messages[&key]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| panic!("{path}: missing or empty {key}"));
            let counted = matches!(
                field,
                "agents" | "routines" | "terminals" | "other" | "active"
            );
            assert!(
                value.matches("{count}").count() == usize::from(counted)
                    && !value.replace("{count}", "").contains(['{', '}']),
                "{path}: invalid parameters for {key}"
            );
            writeln!(source, "{field}: {value:?},").unwrap();
        }
        source.push_str("};\n");
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("indicator.rs"), source).unwrap();
}
