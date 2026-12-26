//! The form pages: the adapter instances, and the bridged devices with their mappings.
//!
//! Nothing on these pages knows a key of the configuration. The fields come from
//! `matter-rs-ui-core`'s form module, which reads them from the schemas the service hands out;
//! this module draws a field by the kind of its control and turns what the user does into an
//! edit. The edit changes the text of the file in place, and the text is checked and written
//! like the text of the configuration page.

use std::collections::BTreeSet;

use leptos::html::Input;
use leptos::prelude::*;
use leptos::task::spawn_local;
use matter_rs_ui_core::api::{Document, Failure, File, Request};
use matter_rs_ui_core::document::Path;
use matter_rs_ui_core::editor::Editor;
use matter_rs_ui_core::form::{self, Context, Control, Edit, Field, InputKind, Section};
use matter_rs_ui_core::schema::Schemas;
use matter_rs_ui_core::text::opening;

use super::{EditorBar, FailureNote};
use crate::session::Session;

/// What a form page works on: the schemas with the adapters of the configuration, the file
/// the section is edited in, and that file as the service shows it.
type Opened = (Context, File, Document);

/// Asks the service for everything a form page needs.
async fn open(session: Session, section: Section) -> Result<Opened, Failure> {
    let schemas: Schemas = session.call(Request::schema()).await?;
    let configuration: Document = session.call(Request::read(File::Config)).await?;
    let context = Context::new(schemas, &configuration.toml);
    let devices = match section {
        // Not asked: the adapters are in the configuration file.
        Section::Adapters => Err(Failure::unreachable("not asked")),
        Section::Devices => session.call(Request::read(File::Devices)).await,
    };
    let (file, document) = form::target(section, configuration, devices)?;
    Ok((context, file, document))
}

/// A form page for one section of the configuration.
#[component]
pub(crate) fn FormsPage(section: Section) -> impl IntoView {
    let session = expect_context::<Session>();
    let editor = RwSignal::new(None::<Editor>);
    let context = RwSignal::new(None::<Context>);
    let load_failure = RwSignal::new(None::<Failure>);
    // Why the last edit was not carried out.
    let refused = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    // The entries whose forms are unfolded; kept here so that they stay unfolded when the
    // forms are drawn again.
    let unfolded = RwSignal::new(BTreeSet::<String>::new());

    let load = move || {
        busy.set(true);
        spawn_local(async move {
            match open(session, section).await {
                Ok((opened, file, document)) => {
                    context.set(Some(opened));
                    editor.set(Some(Editor::open(file, document)));
                    load_failure.set(None);
                    refused.set(None);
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

    // Every control of the forms ends here: the edit is carried out on the text of the file.
    let on_edit = Callback::new(move |edit: Edit| {
        let result = editor.with_untracked(|editor| {
            let editor = editor.as_ref()?;
            context
                .with_untracked(|context| Some(form::apply(context.as_ref()?, &editor.text, &edit)))
        });
        match result {
            Some(Ok(text)) => {
                refused.set(None);
                // The mappings follow the adapters of the configuration as it is edited.
                if editor.with_untracked(|e| e.as_ref().map(Editor::file)) == Some(File::Config) {
                    context.update(|context| {
                        if let Some(context) = context {
                            context.set_configuration(&text);
                        }
                    });
                }
                editor.update(|editor| {
                    if let Some(editor) = editor {
                        editor.text = text;
                    }
                });
            }
            Some(Err(error)) => refused.set(Some(error.to_string())),
            None => {}
        }
    });

    // The forms of the text as it stands. They are drawn again only when their structure
    // changes, so that typing into a field leaves the field alone.
    let fields = Memo::new(move |_| {
        editor.with(|editor| {
            let editor = editor.as_ref()?;
            context.with(|context| {
                Some(
                    form::entries(context.as_ref()?, &editor.text, section)
                        .map_err(|error| error.to_string()),
                )
            })
        })
    });
    let structure = Memo::new(move |_| {
        fields.with(|fields| match fields {
            Some(Ok(fields)) => fields
                .iter()
                .map(Field::structure)
                .collect::<Vec<_>>()
                .join(";"),
            Some(Err(error)) => format!("!{error}"),
            None => String::new(),
        })
    });

    let place = Memo::new(move |_| {
        editor.with(|editor| {
            editor
                .as_ref()
                .map(|editor| (editor.file().title(), editor.path().to_owned()))
        })
    });
    let dirty = Memo::new(move |_| editor.with(|e| e.as_ref().is_some_and(Editor::is_dirty)));
    let text = Memo::new(move |_| {
        editor.with(|editor| {
            editor
                .as_ref()
                .map(|editor| editor.text.clone())
                .unwrap_or_default()
        })
    });
    let new_entry = NodeRef::<Input>::new();
    let add_entry = move |_| {
        let Some(input) = new_entry.get_untracked() else {
            return;
        };
        let key = input.value();
        on_edit.run(Edit::AddEntry {
            path: section.path(),
            key: key.clone(),
        });
        if refused.with_untracked(Option::is_none) {
            input.set_value("");
            unfolded.update(|unfolded| {
                unfolded.insert(section.path().key(key.trim()).to_string());
            });
        }
    };

    let title = match section {
        Section::Adapters => "Adapters",
        Section::Devices => "Device setup",
    };
    view! {
        <h2>{title}</h2>
        <p class="muted">
            {move || opening(
                place.get().map(|(file, path)| {
                    format!(
                        "The {}s of the {file} {path}. Every field is a key of the file; an empty field is a key the file does not have.",
                        section.noun(),
                    )
                }),
                load_failure.with(Option::is_some),
            )}
            <Show when=move || dirty.get()>" — changed, not saved"</Show>
        </p>
        {move || load_failure.get().map(|failure| view! { <FailureNote failure /> })}
        {move || {
            // Read, not only tracked: a memo that was never read has computed nothing and
            // hears of no change.
            let _structure = structure.get();
            match fields.get_untracked() {
                Some(Ok(fields)) => {
                    fields
                        .into_iter()
                        .map(|field| entry_view(field, on_edit, unfolded))
                        .collect_view()
                        .into_any()
                }
                Some(Err(error)) => {
                    view! {
                        <p class="notice bad">
                            {format!("The forms cannot be shown: {error}. Use the configuration page.")}
                        </p>
                    }
                        .into_any()
                }
                None => ().into_any(),
            }
        }}
        <Show when=move || place.get().is_some()>
            <div class="actions">
                <input
                    node_ref=new_entry
                    type="text"
                    class="field-input short"
                    autocomplete="off"
                    spellcheck="false"
                    placeholder=format!("id of a new {}", section.noun())
                    aria-label=format!("The id of a new {}", section.noun())
                />
                <button type="button" on:click=add_entry>
                    {format!("Add {}", section.noun())}
                </button>
            </div>
        </Show>
        {move || refused.get().map(|message| view! { <p class="notice bad">{message}</p> })}
        <EditorBar editor busy on_load=Callback::new(move |()| load()) />
        <details class="file-text">
            <summary>"The text of the file as it will be saved"</summary>
            <pre>{move || text.get()}</pre>
        </details>
    }
}

/// The form of one entry of the section: an adapter or a device, folded until it is opened.
fn entry_view(
    field: Field,
    on_edit: Callback<Edit>,
    unfolded: RwSignal<BTreeSet<String>>,
) -> AnyView {
    let id = field.path.to_string();
    let open = unfolded.with_untracked(|unfolded| unfolded.contains(&id));
    let label = field.label.clone();
    let path = field.path.clone();
    let toggled = {
        let id = id.clone();
        move |event: leptos::ev::Event| {
            let is_open = event_target::<web_sys::HtmlDetailsElement>(&event).open();
            unfolded.update(|unfolded| {
                if is_open {
                    unfolded.insert(id.clone());
                } else {
                    unfolded.remove(&id);
                }
            });
        }
    };
    view! {
        <details class="entry" open=open on:toggle=toggled>
            <summary>
                <span class="entry-id">{label}</span>
                <button
                    type="button"
                    class="link"
                    on:click=move |_| on_edit.run(Edit::Remove { path: path.clone() })
                >
                    "Remove"
                </button>
            </summary>
            <p class="hint">{field.description.clone()}</p>
            {control_view(field, on_edit)}
        </details>
    }
    .into_any()
}

/// One field: its label, what the schema says about it, and its control.
fn field_view(field: Field, on_edit: Callback<Edit>) -> AnyView {
    let removable = field.removable();
    let path = field.path.clone();
    let mut note = field.description.clone();
    if !field.hint.is_empty() {
        if !note.is_empty() {
            note.push_str(" — ");
        }
        note.push_str(&field.hint);
    }
    let label = field.label.clone();
    let required = field.required;
    view! {
        <div class="field">
            <div class="field-head">
                <span class="field-label">{label}</span>
                <Show when=move || required>
                    <span class="required" title="The file must have this key">"*"</span>
                </Show>
                <Show when=move || removable>
                    <button
                        type="button"
                        class="link"
                        on:click={
                            let path = path.clone();
                            move |_| on_edit.run(Edit::Remove { path: path.clone() })
                        }
                    >
                        "Remove"
                    </button>
                </Show>
            </div>
            {control_view(field, on_edit)}
            <p class="hint">{note}</p>
        </div>
    }
    .into_any()
}

/// The fields of a table or an array.
fn fields_view(fields: Vec<Field>, on_edit: Callback<Edit>) -> AnyView {
    fields
        .into_iter()
        .map(|field| field_view(field, on_edit))
        .collect_view()
        .into_any()
}

/// A line to name a new entry of a table with free keys.
fn add_key_view(path: Path, on_edit: Callback<Edit>) -> AnyView {
    let input = NodeRef::<Input>::new();
    let add = move |_| {
        if let Some(input) = input.get_untracked() {
            on_edit.run(Edit::AddEntry {
                path: path.clone(),
                key: input.value(),
            });
        }
    };
    view! {
        <div class="actions">
            <input
                node_ref=input
                type="text"
                class="field-input short"
                autocomplete="off"
                spellcheck="false"
                placeholder="name of a new entry"
                aria-label="The name of a new entry"
            />
            <button type="button" on:click=add>"Add entry"</button>
        </div>
    }
    .into_any()
}

/// The control of a field.
fn control_view(field: Field, on_edit: Callback<Edit>) -> AnyView {
    let Field {
        path,
        label,
        required,
        control,
        ..
    } = field;
    let set = {
        let path = path.clone();
        move |text: String| {
            on_edit.run(Edit::Set {
                path: path.clone(),
                text,
            });
        }
    };
    match control {
        Control::Input { kind, value } => {
            let inputmode = match kind {
                InputKind::Integer => "numeric",
                InputKind::Number => "decimal",
                InputKind::Text | InputKind::Toml => "text",
            };
            let placeholder = match kind {
                InputKind::Toml => "a TOML value: \"text\", 5, true, { a = 1 }",
                _ => "",
            };
            view! {
                <input
                    type="text"
                    class="field-input"
                    inputmode=inputmode
                    autocomplete="off"
                    spellcheck="false"
                    placeholder=placeholder
                    aria-label=label
                    value=value
                    on:change=move |event| set(event_target_value(&event))
                />
            }
            .into_any()
        }
        Control::Select { value, options } => {
            let unset = (!required || value.is_none()).then(|| {
                view! {
                    <option value="" selected=value.is_none()>
                        "(not set)"
                    </option>
                }
            });
            let options = options
                .into_iter()
                .map(|option| {
                    let selected = value.as_deref() == Some(option.as_str());
                    let text = option.clone();
                    view! {
                        <option value=option selected=selected>
                            {text}
                        </option>
                    }
                })
                .collect_view();
            view! {
                <select
                    class="field-input"
                    aria-label=label
                    on:change=move |event| set(event_target_value(&event))
                >
                    {unset}
                    {options}
                </select>
            }
            .into_any()
        }
        Control::Group { fields, open } => {
            let add = open.then(|| add_key_view(path, on_edit));
            view! {
                <div class="group">
                    {fields_view(fields, on_edit)}
                    {add}
                </div>
            }
            .into_any()
        }
        Control::List { items } => {
            view! {
                <div class="group">
                    {fields_view(items, on_edit)}
                    <div class="actions">
                        <button
                            type="button"
                            on:click=move |_| on_edit.run(Edit::AddItem { path: path.clone() })
                        >
                            "Add item"
                        </button>
                    </div>
                </div>
            }
            .into_any()
        }
        Control::Choice {
            variants,
            selected,
            inner,
        } => {
            let unset = selected.is_none().then(|| {
                view! {
                    <option value="" selected=true>
                        "(not set)"
                    </option>
                }
            });
            let options = variants
                .into_iter()
                .enumerate()
                .map(|(position, variant)| {
                    view! {
                        <option value=position.to_string() selected=selected == Some(position)>
                            {variant}
                        </option>
                    }
                })
                .collect_view();
            let choose = move |event| {
                if let Ok(variant) = event_target_value(&event).parse::<usize>() {
                    on_edit.run(Edit::Choose {
                        path: path.clone(),
                        variant,
                    });
                }
            };
            view! {
                <select class="field-input short" aria-label=label on:change=choose>
                    {unset}
                    {options}
                </select>
                {inner.map(|inner| control_view(*inner, on_edit))}
            }
            .into_any()
        }
        Control::Absent => {
            view! {
                <button type="button" on:click=move |_| on_edit.run(Edit::Create { path: path.clone() })>
                    "Add"
                </button>
            }
            .into_any()
        }
        Control::Mismatch { value } => {
            view! {
                <p class="notice warning">
                    "The file has "
                    <code>{value}</code>
                    " here, which is not what the service expects. It can be removed here and changed on the configuration page."
                </p>
            }
            .into_any()
        }
    }
}
