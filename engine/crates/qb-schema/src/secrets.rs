//! Key classification shared by source initialization, evidence, and MCP.

use serde_json::{Map, Value};

/// Match credential words and key phrases after splitting separators and camel case.
pub fn is_secret_key(key: &str) -> bool {
    const WORDS: &[&str] = &[
        "token", "secret", "password", "passwd", "pwd", "passphrase",
        "credential", "credentials", "apikey",
    ];
    const KEY_PREFIXES: &[&str] = &[
        "api", "secret", "access", "private", "auth", "app", "client",
        "signing", "encryption", "master",
    ];
    let mut words = Vec::new();
    for part in key.split(['_', '-', '.', ' ']).filter(|part| !part.is_empty()) {
        let mut chars = part.char_indices().peekable();
        let mut start = 0;
        let mut previous = None::<char>;
        while let Some((index, current)) = chars.next() {
            if current.is_uppercase() && previous.is_some_and(|previous| {
                previous.is_lowercase() || previous.is_numeric()
                    || (previous.is_uppercase() && chars.peek().is_some_and(|(_, next)| next.is_lowercase()))
            }) {
                words.push(part[start..index].to_lowercase());
                start = index;
            }
            previous = Some(current);
        }
        words.push(part[start..].to_lowercase());
    }
    words == ["key"]
        || words.iter().any(|word| WORDS.contains(&word.as_str()))
        || words.windows(2).any(|pair| pair[1] == "key" && KEY_PREFIXES.contains(&pair[0].as_str()))
}

/// Identify top-level arguments that contain a credential anywhere in their value.
pub fn secret_top_level_keys(args: &Map<String, Value>) -> Vec<String> {
    fn has_secret(value: &Value) -> bool {
        match value {
            Value::Object(fields) => fields.iter().any(|(key, value)| is_secret_key(key) || has_secret(value)),
            Value::Array(items) => items.iter().any(has_secret),
            _ => false,
        }
    }
    args.iter()
        .filter(|(key, value)| is_secret_key(key) || has_secret(value))
        .map(|(key, _)| key.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_credential_keys_by_word() {
        for key in [
            "key", "KEY", "APIKey", "apiKey", "APIKEY", "API_TOKEN", "oauthToken",
            "clientSecret", "db_password", "ssh-passphrase", "user.passwd", "proxy pwd",
            "serviceCredentials", "login_credential", "service.access_key", "private-key",
            "auth.key", "app key", "clientKey", "signing_key", "encryptionKey", "MASTER_KEY",
        ] {
            assert!(is_secret_key(key), "{key}");
        }
        for key in [
            "primary_key", "sort_key", "keyword", "monkey", "key_column", "primaryKey",
            "SORT_KEY", "primary-key", "sort.key", "key column", "keyCount", "monkeyType",
            "tokenizer", "passwordless", "secretary", "client/key", "access_keyed",
        ] {
            assert!(!is_secret_key(key), "{key}");
        }
    }
}
