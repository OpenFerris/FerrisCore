//! Process-wide audit events.
//!
//! The writers live in the host (`ferris-server`'s `observability`), but the
//! operations worth recording happen *below* it: a login is completed in
//! `ferris-api`, a file read in `ferris-files`. Depending on the server from
//! either crate would invert the graph, so this module is the seam: a plain
//! event type, a sink installed once by the composition root, and a `record`
//! that is a no-op when no host is listening (tests, a library embedder).
//!
//! A sink is a `Fn` that must not block the caller: the server's sink spawns
//! the database write and returns immediately, so an audit failure can never
//! turn a successful login into an error.

use std::fmt;
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};

/// One auditable operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AuditEvent {
    /// A session was opened (`Activity Log`, operation `login`).
    Login { user: String, ip: String },
    /// A session was closed by the caller (`Activity Log`, operation `logout`).
    Logout { user: String, ip: String },
    /// A login was refused (`Activity Log`, operation `login_failed`). The
    /// `user` is the resolved account id, or `unknown` when the submitted
    /// identity matched no row; the password and any second-factor code are
    /// never part of the event.
    LoginFailed { user: String, ip: String },
    /// A stored file was read or exported (`Access Log`).
    FileAccess {
        user: String,
        file_type: String,
        reference: String,
    },
    /// An app moved through its lifecycle (`Activity Log`, operation
    /// `app_<action>`).
    ///
    /// Emitted by the CLI after `app install`/`enable`/`disable`/`uninstall`
    /// commits, so the record names who did it even though the command runs
    /// outside an HTTP request. `action` is the lifecycle verb (`install`,
    /// `enable`, `disable`, `uninstall`); `principal` is the operating user —
    /// `Administrator` for a local run with no session.
    AppLifecycle {
        app: String,
        action: String,
        principal: String,
    },
    /// A document write was committed (`Audit Event`).
    ///
    /// Emitted by the host's append-only document-audit hook for every
    /// insert/update/submit/cancel/trash. `actor` is the ambient user of the
    /// write (or the engine context's principal when the operation runs without
    /// one); `app` is the plugin whose dispatch caused the write, empty for a
    /// framework-originated one; `action` is the lifecycle verb (`insert`,
    /// `update`, `submit`, `cancel`, `trash`). The hook never reads any of these
    /// from the request body, so a caller cannot forge the trail.
    DocumentWrite {
        actor: String,
        app: String,
        doctype: String,
        name: String,
        action: String,
    },
}

impl fmt::Display for AuditEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Login { user, ip } => write!(f, "login user={user} ip={ip}"),
            Self::Logout { user, ip } => write!(f, "logout user={user} ip={ip}"),
            Self::LoginFailed { user, ip } => write!(f, "login_failed user={user} ip={ip}"),
            Self::FileAccess {
                user,
                file_type,
                reference,
            } => write!(
                f,
                "file_access user={user} file_type={file_type} reference={reference}"
            ),
            Self::AppLifecycle {
                app,
                action,
                principal,
            } => write!(
                f,
                "app_lifecycle app={app} action={action} principal={principal}"
            ),
            Self::DocumentWrite {
                actor,
                app,
                doctype,
                name,
                action,
            } => write!(
                f,
                "document_write actor={actor} app={app} doctype={doctype} name={name} action={action}"
            ),
        }
    }
}

type Sink = dyn Fn(&AuditEvent) + Send + Sync;

static SINK: OnceLock<Arc<Sink>> = OnceLock::new();

/// Install the process-wide audit sink.
///
/// Returns `false` when a sink was already installed (the first one wins, so a
/// hot reload cannot swap the writer under an in-flight request).
pub fn set_sink(sink: Arc<Sink>) -> bool {
    SINK.set(sink).is_ok()
}

/// Record `event`. A no-op until a sink is installed.
pub fn record(event: AuditEvent) {
    if let Some(sink) = SINK.get() {
        sink(&event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Recording without a host is safe: the library embedder and the unit
    /// tests run every login path without a sink.
    #[test]
    fn recording_without_a_sink_is_a_no_op() {
        record(AuditEvent::Login {
            user: "ada@example.com".into(),
            ip: "127.0.0.1".into(),
        });
    }

    /// The CLI writes the audit line and a log consumer may persist the event
    /// as JSON, so both representations must carry the app, the action and the
    /// principal.
    #[test]
    fn an_app_lifecycle_event_renders_and_serialises_its_principal() {
        let event = AuditEvent::AppLifecycle {
            app: "crm".into(),
            action: "enable".into(),
            principal: "Administrator".into(),
        };

        assert_eq!(
            event.to_string(),
            "app_lifecycle app=crm action=enable principal=Administrator"
        );

        let json = serde_json::to_value(&event).expect("event encodes");
        assert_eq!(json["event"], "app_lifecycle");
        assert_eq!(json["app"], "crm");
        assert_eq!(json["action"], "enable");
        assert_eq!(json["principal"], "Administrator");
        let decoded: AuditEvent = serde_json::from_value(json).expect("event decodes");
        assert_eq!(decoded, event);
    }

    /// The document trail is structured: every reader (the `Audit Event` rows,
    /// an external log) can tell which app, document and action it describes
    /// without parsing a sentence.
    #[test]
    fn a_document_write_event_renders_and_serialises_its_coordinates() {
        let event = AuditEvent::DocumentWrite {
            actor: "ada@example.com".into(),
            app: "crm".into(),
            doctype: "Equipo".into(),
            name: "EQ-1".into(),
            action: "update".into(),
        };

        assert_eq!(
            event.to_string(),
            "document_write actor=ada@example.com app=crm doctype=Equipo name=EQ-1 action=update"
        );

        let json = serde_json::to_value(&event).expect("event encodes");
        assert_eq!(json["event"], "document_write");
        assert_eq!(json["actor"], "ada@example.com");
        assert_eq!(json["app"], "crm");
        assert_eq!(json["doctype"], "Equipo");
        assert_eq!(json["name"], "EQ-1");
        assert_eq!(json["action"], "update");
        let decoded: AuditEvent = serde_json::from_value(json).expect("event decodes");
        assert_eq!(decoded, event);
    }
}
