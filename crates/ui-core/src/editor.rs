//! The state of the configuration editor.
//!
//! The editor holds one file as the service showed it (secrets replaced by the placeholder),
//! the text the user is changing, and what the service last said about it. Every answer of the
//! service is fed into it through one method, so that what the user sees after a validation, a
//! write or a reload is decided here and tested natively.

use crate::api::{Diagnostic, Document, Failure, File, ReloadReport, Request, Validation, Written};
use crate::text::reload_summary;

/// How a [`Notice`] is meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Something worked.
    Good,
    /// Something worked, with a reservation.
    Warning,
    /// Something did not work.
    Bad,
}

/// What the editor tells the user about the last thing it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// How it is meant.
    pub level: Level,
    /// The text.
    pub text: String,
}

impl Notice {
    fn new(level: Level, text: impl Into<String>) -> Self {
        Self {
            level,
            text: text.into(),
        }
    }
}

/// One file in the editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Editor {
    file: File,
    path: String,
    etag: String,
    /// The text of the version `etag` names, as the service shows it.
    loaded: String,
    /// The text as the user changed it.
    pub text: String,
    /// What the service said about the text when it was last checked or refused.
    pub diagnostics: Vec<Diagnostic>,
    /// The outcome of the last action.
    pub notice: Option<Notice>,
    /// Whether the last write was refused because the file changed on the server.
    conflict: bool,
}

impl Editor {
    /// The editor over a file the service just showed.
    #[must_use]
    pub fn open(file: File, document: Document) -> Self {
        Self {
            file,
            path: document.path,
            etag: document.etag,
            text: document.toml.clone(),
            loaded: document.toml,
            diagnostics: Vec::new(),
            notice: None,
            conflict: false,
        }
    }

    /// The file.
    #[must_use]
    pub fn file(&self) -> File {
        self.file
    }

    /// The path of the file on the server.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The entity tag of the version the edits are based on.
    #[must_use]
    pub fn etag(&self) -> &str {
        &self.etag
    }

    /// The text of the version the edits are based on.
    #[must_use]
    pub fn loaded(&self) -> &str {
        &self.loaded
    }

    /// Whether the text differs from the version it is based on.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.text != self.loaded
    }

    /// Whether the last write was refused because the file changed on the server. The user
    /// then decides: load the current version and lose the edits, or keep the text to copy it.
    #[must_use]
    pub fn has_conflict(&self) -> bool {
        self.conflict
    }

    /// The request that checks the text.
    #[must_use]
    pub fn validate_request(&self) -> Request {
        Request::validate(self.file, &self.text)
    }

    /// The request that writes the text, naming the version it is based on.
    #[must_use]
    pub fn write_request(&self) -> Request {
        Request::write(self.file, &self.text, &self.etag)
    }

    /// Takes the answer to a validation.
    pub fn validated(&mut self, answer: Result<Validation, Failure>) {
        match answer {
            Ok(validation) => {
                let warnings = validation.diagnostics.len();
                self.notice = Some(if !validation.valid {
                    Notice::new(Level::Bad, "The text is not valid.")
                } else if warnings > 0 {
                    Notice::new(Level::Warning, "The text is valid, with warnings.")
                } else {
                    Notice::new(Level::Good, "The text is valid.")
                });
                self.diagnostics = validation.diagnostics;
            }
            Err(failure) => self.failed("The text could not be checked", failure),
        }
    }

    /// Takes the answer to a write of `sent`, the text the request carried.
    pub fn written(&mut self, sent: &str, answer: Result<Written, Failure>) {
        match answer {
            Ok(written) => {
                self.etag = written.etag;
                sent.clone_into(&mut self.loaded);
                self.conflict = false;
                let mut text = String::from("Saved.");
                if !written.backup.is_empty() {
                    text.push_str(&format!(
                        " The previous version is kept as {}.",
                        written.backup
                    ));
                }
                text.push_str(
                    " The running service has not changed yet: reload applies adapters and \
                     devices, a restart applies everything.",
                );
                let level = if written.diagnostics.is_empty() {
                    Level::Good
                } else {
                    Level::Warning
                };
                self.notice = Some(Notice::new(level, text));
                self.diagnostics = written.diagnostics;
            }
            Err(failure) if failure.is_conflict() => {
                self.conflict = true;
                self.diagnostics.clear();
                self.notice = Some(Notice::new(
                    Level::Bad,
                    format!(
                        "Not saved: the {} changed on the server since it was loaded here (or \
                         the service restarted). Load the current version to go on; the text \
                         below stays until then, so that changes can be copied.",
                        self.file.title()
                    ),
                ));
            }
            Err(failure) if failure.is_invalid() => {
                self.notice = Some(Notice::new(Level::Bad, "Not saved: the text is not valid."));
                self.diagnostics = failure.diagnostics;
            }
            Err(failure) => self.failed("Not saved", failure),
        }
    }

    /// Takes the answer to a reload of the configuration into the running service.
    pub fn reloaded(&mut self, answer: Result<ReloadReport, Failure>) {
        match answer {
            Ok(report) => {
                let level = if report.result == "applied" && report.restart_required.is_empty() {
                    Level::Good
                } else {
                    Level::Warning
                };
                self.notice = Some(Notice::new(level, reload_summary(&report)));
                self.diagnostics = report.diagnostics;
            }
            Err(failure) if failure.is_invalid() => {
                self.notice = Some(Notice::new(
                    Level::Bad,
                    format!("Not reloaded: {}", failure.message),
                ));
                self.diagnostics = failure.diagnostics;
            }
            Err(failure) => self.failed("Not reloaded", failure),
        }
    }

    fn failed(&mut self, what: &str, failure: Failure) {
        self.notice = Some(Notice::new(
            Level::Bad,
            format!("{what}: {}", failure.message),
        ));
        if !failure.diagnostics.is_empty() {
            self.diagnostics = failure.diagnostics;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Editor, Level};
    use crate::api::{
        Diagnostic, Document, Failure, File, Method, ReloadReport, Validation, Written,
    };

    fn editor() -> Editor {
        Editor::open(
            File::Config,
            Document {
                path: String::from("/etc/matter-rs/config.toml"),
                etag: String::from("\"one\""),
                redacted: String::from("<redacted>"),
                toml: String::from("[node]\npasscode = \"<redacted>\"\n"),
            },
        )
    }

    fn diagnostic(severity: &str) -> Diagnostic {
        Diagnostic {
            severity: severity.to_owned(),
            file: None,
            line: 2,
            column: 1,
            message: String::from("something"),
        }
    }

    fn failure(status: u16, code: &str) -> Failure {
        Failure {
            status,
            code: code.to_owned(),
            message: format!("{code} happened"),
            ..Failure::unreachable("")
        }
    }

    fn level(editor: &Editor) -> Level {
        editor.notice.as_ref().expect("a notice").level
    }

    #[test]
    fn a_fresh_editor_is_clean_and_knows_its_version() {
        let mut editor = editor();
        assert!(!editor.is_dirty());
        assert!(!editor.has_conflict());
        assert_eq!(editor.path(), "/etc/matter-rs/config.toml");
        assert_eq!(editor.etag(), "\"one\"");
        assert_eq!(editor.notice, None);

        editor.text.push_str("# a comment\n");
        assert!(editor.is_dirty());
        let request = editor.write_request();
        assert_eq!(request.method, Method::Put);
        assert_eq!(request.if_match.as_deref(), Some("\"one\""));
        assert_eq!(request.body.as_deref(), Some(editor.text.as_str()));
        assert_eq!(editor.validate_request().path, "/api/v1/config/validate");
    }

    #[test]
    fn a_validation_shows_the_loaders_diagnostics() {
        let mut editor = editor();
        editor.validated(Ok(Validation {
            valid: false,
            diagnostics: vec![diagnostic("error")],
        }));
        assert_eq!(level(&editor), Level::Bad);
        assert_eq!(editor.diagnostics, [diagnostic("error")]);

        editor.validated(Ok(Validation {
            valid: true,
            diagnostics: vec![diagnostic("warning")],
        }));
        assert_eq!(level(&editor), Level::Warning);
        assert_eq!(editor.diagnostics, [diagnostic("warning")]);

        editor.validated(Ok(Validation {
            valid: true,
            diagnostics: Vec::new(),
        }));
        assert_eq!(level(&editor), Level::Good);
        assert!(editor.diagnostics.is_empty());

        editor.validated(Err(failure(0, "unreachable")));
        assert_eq!(level(&editor), Level::Bad);
        assert!(editor.notice.unwrap().text.contains("unreachable happened"));
    }

    #[test]
    fn a_write_moves_the_editor_to_the_new_version() {
        let mut editor = editor();
        editor.text.push_str("# changed\n");
        let sent = editor.text.clone();
        editor.written(
            &sent,
            Ok(Written {
                etag: String::from("\"two\""),
                path: String::new(),
                backup: String::from("/etc/matter-rs/config.toml.bak"),
                diagnostics: Vec::new(),
            }),
        );
        assert_eq!(editor.etag(), "\"two\"");
        assert!(!editor.is_dirty());
        assert_eq!(level(&editor), Level::Good);
        let text = editor.notice.clone().unwrap().text;
        assert!(text.contains("config.toml.bak"), "{text}");
        assert!(text.contains("reload"), "{text}");

        // What was typed while the write was under way stays a change.
        editor.text.push_str("# typed meanwhile\n");
        editor.written(
            &sent,
            Ok(Written {
                etag: String::from("\"three\""),
                diagnostics: vec![diagnostic("warning")],
                ..Written::default()
            }),
        );
        assert!(editor.is_dirty());
        assert_eq!(level(&editor), Level::Warning);
    }

    #[test]
    fn a_stale_version_is_refused_and_shown() {
        let mut editor = editor();
        editor.text.push_str("# mine\n");
        let sent = editor.text.clone();
        editor.written(&sent, Err(failure(412, "config_changed")));
        assert!(editor.has_conflict());
        assert_eq!(level(&editor), Level::Bad);
        // Nothing of the user's text is lost, and the editor still names the old version.
        assert_eq!(editor.text, sent);
        assert_eq!(editor.etag(), "\"one\"");
        assert!(editor.is_dirty());
        let text = editor.notice.clone().unwrap().text;
        assert!(text.contains("changed on the server"), "{text}");
    }

    #[test]
    fn an_invalid_write_shows_why() {
        let mut editor = editor();
        let mut invalid = failure(422, "invalid_config");
        invalid.diagnostics = vec![diagnostic("error")];
        editor.written("x", Err(invalid));
        assert!(!editor.has_conflict());
        assert_eq!(editor.diagnostics, [diagnostic("error")]);
        assert_eq!(editor.etag(), "\"one\"");

        editor.written("x", Err(failure(403, "token_required")));
        let text = editor.notice.clone().unwrap().text;
        assert!(text.starts_with("Not saved: token_required"), "{text}");
    }

    #[test]
    fn a_reload_reports_what_it_did() {
        let mut editor = editor();
        editor.reloaded(Ok(ReloadReport {
            result: String::from("applied"),
            message: String::from("the configuration was reloaded"),
            ..ReloadReport::default()
        }));
        assert_eq!(level(&editor), Level::Good);

        editor.reloaded(Ok(ReloadReport {
            result: String::from("applied"),
            message: String::from("the configuration was reloaded"),
            restart_required: vec![String::from("network.port")],
            ..ReloadReport::default()
        }));
        assert_eq!(level(&editor), Level::Warning);
        assert!(editor.notice.clone().unwrap().text.contains("network.port"));

        let mut invalid = failure(422, "invalid_config");
        invalid.diagnostics = vec![diagnostic("error")];
        editor.reloaded(Err(invalid));
        assert_eq!(level(&editor), Level::Bad);
        assert_eq!(editor.diagnostics.len(), 1);

        editor.reloaded(Err(failure(409, "reload_refused")));
        assert!(
            editor
                .notice
                .clone()
                .unwrap()
                .text
                .starts_with("Not reloaded")
        );
    }
}
