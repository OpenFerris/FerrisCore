use super::*;
use crate::error::ConfigError;
use serde::Deserialize;

#[test]
fn connection_url_percent_encodes_credentials() {
    let cfg = DatabaseConfig {
        r#type: DatabaseType::Postgres,
        host: "db.internal".into(),
        port: 5432,
        name: "app/db".into(),
        user: "us@er".into(),
        password: "p:a#ss/word?x=y".into(),
        max_connections: 5,
        min_connections: 0,
        connect_timeout_secs: 5,
        idle_timeout_secs: 300,
        max_lifetime_secs: 1800,
        slow_query_ms: 500,
        ssl_mode: SslMode::Prefer,
        schema: None,
    };
    assert_eq!(
        cfg.connection_url(),
        "postgres://us%40er:p%3Aa%23ss%2Fword%3Fx%3Dy@db.internal:5432/app%2Fdb"
    );
    // The password must never be able to smuggle in query parameters.
    assert!(!cfg.connection_url().contains("?"));
}

#[test]
fn connection_url_keeps_simple_credentials_as_is() {
    let cfg = DatabaseConfig {
        r#type: DatabaseType::MySQL,
        host: "db.internal".into(),
        port: 3306,
        name: "app".into(),
        user: "ferris".into(),
        password: "plain".into(),
        max_connections: 5,
        min_connections: 0,
        connect_timeout_secs: 5,
        idle_timeout_secs: 300,
        max_lifetime_secs: 1800,
        slow_query_ms: 500,
        ssl_mode: SslMode::Prefer,
        schema: None,
    };
    assert_eq!(
        cfg.connection_url(),
        "mysql://ferris:plain@db.internal:3306/app"
    );
}

#[test]
fn sqlite_memory_uses_sqlx_special_form() {
    let cfg = DatabaseConfig {
        r#type: DatabaseType::SQLite,
        host: String::new(),
        port: 0,
        name: ":memory:".into(),
        user: String::new(),
        password: String::new(),
        max_connections: 1,
        min_connections: 0,
        connect_timeout_secs: 5,
        idle_timeout_secs: 300,
        max_lifetime_secs: 1800,
        slow_query_ms: 500,
        ssl_mode: SslMode::Disable,
        schema: None,
    };
    assert_eq!(cfg.connection_url(), "sqlite::memory:");
}

#[test]
fn debug_output_redacts_secrets_but_serialization_keeps_them() {
    let cfg = DatabaseConfig {
        r#type: DatabaseType::Postgres,
        host: "db.internal".into(),
        port: 5432,
        name: "app".into(),
        user: "ferris".into(),
        password: "super-secret-password".into(),
        max_connections: 5,
        min_connections: 0,
        connect_timeout_secs: 5,
        idle_timeout_secs: 300,
        max_lifetime_secs: 1800,
        slow_query_ms: 500,
        ssl_mode: SslMode::Prefer,
        schema: None,
    };

    let debug = format!("{cfg:?}");
    assert!(
        !debug.contains("super-secret-password"),
        "Debug must not contain the password: {debug}"
    );
    assert!(debug.contains("\"***\""), "Debug must show the placeholder");

    // Serialization is deliberately untouched: the CLI persists and redacts
    // the merged config at display time, so the real value must round-trip.
    let json: serde_json::Value = serde_json::to_value(&cfg).unwrap();
    assert_eq!(json["password"], "super-secret-password");
    assert_eq!(
        serde_json::from_value::<DatabaseConfig>(json)
            .unwrap()
            .password,
        "super-secret-password"
    );

    let auth = AuthConfig {
        password_min_length: 8,
        password_require_uppercase: true,
        password_require_lowercase: true,
        password_require_numbers: true,
        password_require_symbols: false,
        password_min_score: 0,
        max_login_attempts: 5,
        lockout_duration_minutes: 15,
        mfa_issuer: "ferris".into(),
        session_timeout_minutes: 60,
        session_idle_timeout_minutes: 30,
        max_sessions_per_user: 5,
        require_email_verification: false,
        oauth: OAuthConfig::default(),
    };
    let auth_debug = format!("{auth:?}");
    assert!(auth_debug.contains("password_min_length"), "{auth_debug}");
    assert!(
        auth_debug.contains("session_idle_timeout_minutes"),
        "the Debug must expose the idle window: {auth_debug}"
    );
    // The idle window is optional in a config written before Wave 3c; its
    // default is the 30-minute window the server enforced at the time.
    assert_eq!(AuthConfig::default().session_idle_timeout_minutes, 30);
}

/// The email-verification gate is opt-in: a config written before the key
/// existed keeps the old behaviour, where verification was self-service only.
#[test]
fn email_verification_gate_defaults_to_off_for_legacy_configs() {
    assert!(
        !AuthConfig::default().require_email_verification,
        "the gate must default to off"
    );

    let mut legacy = serde_json::to_value(AuthConfig::default()).unwrap();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("require_email_verification");
    let parsed: AuthConfig = serde_json::from_value(legacy).expect("a legacy [auth] parses");
    assert!(!parsed.require_email_verification);

    let enabled: AuthConfig = serde_json::from_value(serde_json::json!({
        "password_min_length": 8,
        "password_require_uppercase": true,
        "password_require_lowercase": true,
        "password_require_numbers": true,
        "password_require_symbols": false,
        "max_login_attempts": 5,
        "lockout_duration_minutes": 15,
        "mfa_issuer": "Ferris",
        "session_timeout_minutes": 60,
        "max_sessions_per_user": 5,
        "require_email_verification": true,
        "oauth": { "providers": [] },
    }))
    .expect("the gate is read when present");
    assert!(enabled.require_email_verification);
}

/// Every `SslMode` round-trips through serde with the spellings libpq/MySQL
/// document.
#[test]
fn ssl_mode_round_trips_with_the_standard_spellings() {
    for (mode, wire) in [
        (SslMode::Disable, "disable"),
        (SslMode::Allow, "allow"),
        (SslMode::Prefer, "prefer"),
        (SslMode::Require, "require"),
        (SslMode::VerifyCa, "verify-ca"),
        (SslMode::VerifyFull, "verify-full"),
    ] {
        let json = serde_json::to_string(&mode).unwrap();
        assert_eq!(json, format!("\"{wire}\""));
        assert_eq!(serde_json::from_str::<SslMode>(&json).unwrap(), mode);
    }
}

/// `load_from` merges TOML first, then YAML, so YAML wins.
#[test]
fn yaml_overrides_toml_in_load_from() {
    #[derive(Deserialize)]
    struct Probe {
        database: ProbeName,
    }
    #[derive(Deserialize)]
    struct ProbeName {
        name: String,
    }

    let dir = std::env::temp_dir().join(format!("ferris-config-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("ferris.toml"),
        "[database]\nname = \"from-toml\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("ferris.yaml"), "database:\n  name: from-yaml\n").unwrap();

    let probe: Probe = Config::figment_for(&dir).extract().unwrap();
    assert_eq!(probe.database.name, "from-yaml");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A missing config directory is `ConfigError::NotFound`, not the `extract()`
/// wall of "missing field" errors the `NotFound` variant used to be
/// unreachable behind.
#[test]
fn load_from_a_missing_directory_is_not_found() {
    let missing = std::env::temp_dir().join(format!("ferris-nope-{}", uuid::Uuid::new_v4()));
    match Config::load_from(&missing) {
        Err(crate::Error::Config(ConfigError::NotFound(what))) => {
            assert!(what.contains(&missing.display().to_string()), "{what}");
        }
        other => panic!("expected ConfigError::NotFound, got {other:?}"),
    }
}

/// A name that is already a sqlite URL is not wrapped a second time.
#[test]
fn sqlite_urls_are_not_double_schemed() {
    let mut cfg = DatabaseConfig {
        r#type: DatabaseType::SQLite,
        name: "sqlite://data/app.db".into(),
        ..DatabaseConfig::default()
    };
    assert_eq!(cfg.connection_url(), "sqlite://data/app.db");
    cfg.name = "file:/tmp/app.db".into();
    assert_eq!(cfg.connection_url(), "file:/tmp/app.db");
    cfg.name = "app.db".into();
    assert_eq!(cfg.connection_url(), "sqlite://app.db");
}

/// `[features]` is real configuration now: missing keys mean "enabled", which
/// is what a config written before the table existed means.
#[test]
fn feature_flags_default_to_true_and_a_partial_table_stays_enabled() {
    let flags = FeatureFlags::default();
    assert!(
        flags.realtime
            && flags.jobs
            && flags.scheduler
            && flags.email
            && flags.files
            && flags.print
            && flags.report
            && flags.search
            && flags.webhooks
    );

    let partial: FeatureFlags =
        serde_json::from_str(r#"{"realtime": false}"#).expect("a partial table parses");
    assert!(!partial.realtime);
    assert!(partial.jobs);
    assert!(partial.email);
    assert!(partial.files);
    assert!(partial.print);
    assert!(partial.report);
    assert!(partial.search);
    assert!(partial.webhooks);

    let round_trip: FeatureFlags =
        serde_json::from_str(&serde_json::to_string(&flags).unwrap()).unwrap();
    assert!(round_trip.scheduler);
}

#[test]
fn config_carries_the_feature_flags() {
    let config = Config::default();
    assert!(config.features.realtime);
    assert!(config.features.email);
    assert!(config.features.report);
}
