//! The configuration page: the configuration file as text, checked and written through the
//! service.

use leptos::html::Textarea;
use leptos::prelude::*;
use leptos::task::spawn_local;
use matter_rs_ui_core::api::{Document, Failure, File, Request};
use matter_rs_ui_core::editor::{Editor, Level};
use matter_rs_ui_core::text::utf16_offset;

use super::{Diagnostics, FailureNote};
use crate::session::Session;

/// The configuration page.
#[component]
pub(crate) fn ConfigPage() -> impl IntoView {
    let session = expect_context::<Session>();
    let editor = RwSignal::new(None::<Editor>);
    let load_failure = RwSignal::new(None::<Failure>);
    let busy = RwSignal::new(false);
    // Counts the versions loaded into the editor. The text field is filled when it changes
    // and is left alone while the user types.
    let version = RwSignal::new(0_u32);
    let area = NodeRef::<Textarea>::new();

    let load = move || {
        busy.set(true);
        spawn_local(async move {
            match session.call::<Document>(Request::read(File::Config)).await {
                Ok(document) => {
                    editor.set(Some(Editor::open(File::Config, document)));
                    load_failure.set(None);
                    version.update(|version| *version += 1);
                }
                Err(failure) => load_failure.set(Some(failure)),
            }
            busy.set(false);
        });
    };
    // Loaded when the page opens, and again with a new token as long as nothing is loaded.
    Effect::new(move |_| {
        session.token.track();
        if editor.with_untracked(Option::is_none) {
            load();
        }
    });
    Effect::new(move |_| {
        version.track();
        if let Some(area) = area.get() {
            area.set_value(&editor.with_untracked(|editor| {
                editor
                    .as_ref()
                    .map(|editor| editor.text.clone())
                    .unwrap_or_default()
            }));
        }
    });

    // One action at a time: the request the editor builds, and what it does with the answer.
    let validate = move |_| {
        let Some(request) = editor.with_untracked(|e| e.as_ref().map(Editor::validate_request))
        else {
            return;
        };
        busy.set(true);
        spawn_local(async move {
            let answer = session.call(request).await;
            editor.update(|editor| {
                if let Some(editor) = editor {
                    editor.validated(answer);
                }
            });
            busy.set(false);
        });
    };
    let save = move |_| {
        let Some(request) = editor.with_untracked(|e| e.as_ref().map(Editor::write_request)) else {
            return;
        };
        let sent = request.body.clone().unwrap_or_default();
        busy.set(true);
        spawn_local(async move {
            let answer = session.call(request).await;
            editor.update(|editor| {
                if let Some(editor) = editor {
                    editor.written(&sent, answer);
                }
            });
            busy.set(false);
        });
    };
    let reload = move |_| {
        busy.set(true);
        spawn_local(async move {
            let answer = session.call(Request::reload()).await;
            editor.update(|editor| {
                if let Some(editor) = editor {
                    editor.reloaded(answer);
                }
            });
            busy.set(false);
        });
    };
    let jump = Callback::new(move |(line, column): (usize, usize)| {
        let Some(area) = area.get_untracked() else {
            return;
        };
        let offset = utf16_offset(&area.value(), line, column);
        let offset = u32::try_from(offset).unwrap_or(u32::MAX);
        let _ = area.focus();
        let _ = area.set_selection_range(offset, offset);
    });

    // What the page shows of the editor, each part redrawn only when it changes.
    let loaded = Memo::new(move |_| editor.with(Option::is_some));
    let path = Memo::new(move |_| {
        editor.with(|editor| editor.as_ref().map(|editor| editor.path().to_owned()))
    });
    let dirty = Memo::new(move |_| editor.with(|e| e.as_ref().is_some_and(Editor::is_dirty)));
    let conflict =
        Memo::new(move |_| editor.with(|e| e.as_ref().is_some_and(Editor::has_conflict)));
    let notice = Memo::new(move |_| editor.with(|e| e.as_ref().and_then(|e| e.notice.clone())));
    let diagnostics = Memo::new(move |_| {
        editor.with(|editor| {
            editor
                .as_ref()
                .map(|editor| editor.diagnostics.clone())
                .unwrap_or_default()
        })
    });
    let idle = move || !busy.get() && loaded.get();

    view! {
        <h2>"Configuration"</h2>
        <p class="muted">
            {move || match path.get() {
                Some(path) => format!("{path} on the service's machine. Secrets read \"<redacted>\" and stay as they are unless replaced."),
                None => String::from("Asking the service…"),
            }}
            <Show when=move || dirty.get()>" — changed, not saved"</Show>
        </p>
        {move || load_failure.get().map(|failure| view! { <FailureNote failure /> })}
        <textarea
            node_ref=area
            class="editor"
            spellcheck="false"
            autocomplete="off"
            aria-label="The configuration file as TOML text"
            disabled=move || !loaded.get()
            on:input=move |event| {
                let text = event_target_value(&event);
                editor.update(|editor| {
                    if let Some(editor) = editor {
                        editor.text = text;
                    }
                });
            }
        ></textarea>
        <div class="actions">
            <button type="button" disabled=move || !idle() on:click=validate>"Validate"</button>
            <button type="button" disabled=move || !(idle() && dirty.get()) on:click=save>
                "Save"
            </button>
            <button type="button" disabled=move || !idle() on:click=reload>
                "Reload the service"
            </button>
            <button
                type="button"
                class:attention=move || conflict.get()
                disabled=move || busy.get()
                on:click=move |_| load()
            >
                {move || {
                    if dirty.get() {
                        "Load the current version (discards the changes)"
                    } else {
                        "Load the current version"
                    }
                }}
            </button>
        </div>
        {move || {
            notice
                .get()
                .map(|notice| {
                    let class = match notice.level {
                        Level::Good => "notice good",
                        Level::Warning => "notice warning",
                        Level::Bad => "notice bad",
                    };
                    view! { <p class=class>{notice.text}</p> }
                })
        }}
        {move || view! { <Diagnostics diagnostics=diagnostics.get() on_pick=jump /> }}
    }
}
