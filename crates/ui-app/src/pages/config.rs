//! The configuration page: the configuration file as text, checked and written through the
//! service.

use leptos::html::Textarea;
use leptos::prelude::*;
use leptos::task::spawn_local;
use matter_rs_ui_core::api::{Document, Failure, File, Request};
use matter_rs_ui_core::editor::Editor;
use matter_rs_ui_core::text::{opening, utf16_offset};

use super::{EditorBar, FailureNote};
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

    view! {
        <h2>"Configuration"</h2>
        <p class="muted">
            {move || opening(
                path.get().map(|path| {
                    format!("{path} on the service's machine. Secrets read \"<redacted>\" and stay as they are unless replaced.")
                }),
                load_failure.with(Option::is_some),
            )}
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
        <EditorBar editor busy on_load=Callback::new(move |()| load()) on_pick=jump />
    }
}
