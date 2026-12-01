//! `GET /api/auth/password-policy` — the active password policy, read-only.
//!
//! The policy is deployment configuration (`[auth] password_min_score` in
//! `config/ferris.toml`), not a Desk setting. The Security screen needs the
//! active `min_score` to explain what the server enforces, but it must not
//! offer an editor that would duplicate the TOML value in a second store. This
//! endpoint projects the process's installed [`PasswordConfig`] and nothing
//! else.
//!
//! There is no write verb on purpose: changing the policy requires editing the
//! configuration file and restarting the process, the same path every other
//! `[auth]` knob follows.

use axum::{
    Json,
    response::{IntoResponse, Response},
};
use ferris_auth::password::{MAX_PASSWORD_SCORE, PasswordConfig};

/// The two numbers the Desk needs: the configured floor and the top of the
/// `0..=4` scale. A process with no installed policy answers the compiled
/// default (`0`, composition-only).
#[must_use]
pub fn policy_scores(policy: Option<&PasswordConfig>) -> (u8, u8) {
    let min_score = policy.map_or(0, |config| config.min_score);
    (min_score.min(MAX_PASSWORD_SCORE), MAX_PASSWORD_SCORE)
}

/// `GET /api/auth/password-policy` — `{ min_score, max_score }`.
pub async fn password_policy() -> Response {
    let (min_score, max_score) = policy_scores(ferris_auth::password::active_password_policy());
    Json(serde_json::json!({
        "min_score": min_score,
        "max_score": max_score,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_installed_policy_reports_the_composition_only_default() {
        assert_eq!(policy_scores(None), (0, MAX_PASSWORD_SCORE));
    }

    #[test]
    fn the_installed_score_is_reported_and_never_exceeds_the_scale() {
        let policy = PasswordConfig {
            min_score: 3,
            ..PasswordConfig::default()
        };
        assert_eq!(policy_scores(Some(&policy)), (3, MAX_PASSWORD_SCORE));

        let out_of_range = PasswordConfig {
            min_score: 9,
            ..PasswordConfig::default()
        };
        assert_eq!(
            policy_scores(Some(&out_of_range)),
            (MAX_PASSWORD_SCORE, MAX_PASSWORD_SCORE)
        );
    }
}
