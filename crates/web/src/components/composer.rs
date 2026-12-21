//! The box a message is written in, with what it runs on where the message chooses that,
//! and the button that sends it: a new session's first message, a chat's, or a message to
//! a session's root, which also chooses the mode the next message runs in. A chat's and a
//! session's can interrupt the reply at work. What sending refused is said under it. Its
//! holder owns the text and what it sends with, and what is attached to it, chosen or
//! pasted, which shows above the text until it is sent.
//! Enter sends, as the terminal's does; Shift, Alt or Option and Enter, or Control and J,
//! starts a new line.

use std::path::PathBuf;

use crate::conversation::composer::{self, Attachments, blank};
use leptos::{html, prelude::*};
use skyhook_media::{Attachment, DecodeError, MAX_IMAGE_BYTES, Refused, Unattachable};
use wasm_bindgen::JsCast;

use super::{Button, FieldNote, Glyph, IconName, Size, StateGlyph, Variant, focus, narrow};

/// What a composer's message starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposerKind {
    /// A chat, which its message chooses the model of.
    Chat,
    /// A message to a session's root, including its first.
    Session,
}

/// What a composer's message attaches, chosen in its bar or pasted into its box: each file
/// read in the page within what a session takes of a file. Files and read failures stay
/// with that message even while its composer is hidden.
#[derive(Clone, Copy)]
pub struct ComposerAttach {
    attached: RwSignal<Attachments>,
    /// Reads end with the message, not the box a change of width draws again.
    tasks: crate::page::Tasks,
}

impl ComposerAttach {
    pub fn new() -> Self {
        Self {
            attached: RwSignal::new(Attachments::default()),
            tasks: crate::page::Tasks::here(),
        }
    }

    pub fn ready<T>(self, use_files: impl FnOnce(&[Attachment]) -> T) -> Option<T> {
        self.attached.with(|held| held.ready().map(use_files))
    }

    pub fn unfinished(self) -> bool {
        self.ready(|files| files.is_empty()) != Some(true)
    }

    pub fn submit(self) {
        self.attached.update_untracked(Attachments::submit);
    }

    pub fn accepted(self) {
        self.attached.update(Attachments::accepted);
    }

    pub fn take(self) -> Vec<Attachment> {
        self.tasks.end();
        std::mem::take(&mut *self.attached.write()).files
    }

    pub fn show(self, files: Vec<Attachment>) {
        self.attached.update(|held| held.files = files);
    }

    fn read(self, files: web_sys::FileList) {
        let files: Vec<_> = (0..files.length()).filter_map(|at| files.get(at)).collect();
        self.attached.update(Attachments::begin);
        self.tasks.spawn(async move {
            for file in files {
                let name = PathBuf::from(file.name());
                let read = match file.size() as u64 > MAX_IMAGE_BYTES {
                    true => Err(Unattachable::from(Refused {
                        file: Some(name),
                        error: DecodeError::TooLarge,
                    })
                    .to_string()),
                    false => {
                        match wasm_bindgen_futures::JsFuture::from(file.array_buffer()).await {
                            Ok(bytes) => {
                                let bytes = js_sys::Uint8Array::new(&bytes).to_vec();
                                (Attachment::of(name, bytes).await)
                                    .map_err(|error| error.to_string())
                            }
                            Err(_) => Err(format!("{} could not be read", file.name())),
                        }
                    }
                };
                self.attached.update(|held| held.read(read));
            }
            self.attached.update(Attachments::finish);
        });
    }
}

/// A second action beside sending, in place of sending on a narrow, empty box.
#[derive(Clone, Copy)]
pub struct Secondary {
    pub label: Signal<Option<String>>,
    pub on_press: Callback<()>,
}

/// A restored draft is ready to append to, not selected for replacement.
pub fn focus_message(field: &web_sys::HtmlTextAreaElement) {
    if let Ok(Some(_)) = document().query_selector("dialog:modal") {
        return;
    }
    let end = field.text_length();
    let _ = field.set_selection_range(end, end);
    focus(field);
}

#[component]
pub fn Composer(
    kind: ComposerKind,
    #[prop(optional)] docked: bool,
    field: NodeRef<html::Textarea>,
    #[prop(into)] placeholder: Signal<String>,
    #[prop(into)] text: Signal<String>,
    #[prop(into)] on_text: Callback<String>,
    /// Button availability. The sender checks again on click or Enter.
    #[prop(into)]
    sendable: Signal<bool>,
    #[prop(into)] on_send: Callback<()>,
    /// The send button's label, where it differs from “Send”.
    #[prop(optional, into)]
    primary: MaybeProp<String>,
    /// The send button is the quiet one, beside continuing what stopped.
    #[prop(optional, into)]
    quiet: Signal<bool>,
    /// A second action beside sending, such as interrupting a root at work.
    #[prop(optional)]
    secondary: Option<Secondary>,
    #[prop(optional, into)] gone: Signal<Option<String>>,
    #[prop(optional, into)] blocked: Signal<bool>,
    attach: ComposerAttach,
    /// What the server refused of the last send.
    #[prop(optional, into)]
    refused: MaybeProp<String>,
    /// The model and mode controls. Their availability can change independently of the field.
    children: Children,
) -> impl IntoView {
    let primary = Signal::derive(move || primary.get().unwrap_or_else(|| "Send".to_owned()));
    let unsendable = Signal::derive(move || !sendable.get());
    let narrow = narrow();
    let note_id = format!(
        "composer-{}-note",
        match kind {
            ComposerKind::Chat => "chat",
            ComposerKind::Session => "session",
        }
    );
    let notes = Memo::new(move |_| {
        attach
            .attached
            .with(|held| composer::notes(held, refused.get()))
    });
    let described = {
        let note_id = note_id.clone();
        move || notes.with(|notes| (!notes.is_empty()).then(|| note_id.clone()))
    };
    let empty =
        Memo::new(move |_| text.with(|text| attach.attached.with(|held| blank(text, &held.files))));
    let actions = move || {
        let phone = narrow.get();
        let stop = secondary.and_then(|action| {
            let label = action.label.get()?;
            Some(view! {
                <Button label=label variant=Variant::Neutral size=Size::Toolbar icon=IconName::Square icon_only=phone on_press=action.on_press/>
            })
        });
        // A message in the box must not hide Interrupt, even on a phone.
        let send = (!phone || stop.is_none() || !empty.get()).then(|| {
            let variant = if quiet.get() || (phone && empty.get()) {
                Variant::Neutral
            } else {
                Variant::Primary
            };
            view! {
                <Button
                    label=primary
                    variant=variant
                    size=Size::Toolbar
                    icon=IconName::ArrowUp
                    icon_only=true
                    disabled=unsendable
                    on_press=on_send
                />
            }
        });
        (stop, send)
    };
    view! {
        <div class="composer" class:composer-docked=docked class:composer-chat=kind == ComposerKind::Chat>
            <div class="composer-box">
                {move || gone.get().map(|gone| view! {
                    <div class="composer-gone">
                        <StateGlyph glyph=Glyph::Needs size=12/>
                        <span><span class="composer-gone-model">{gone}</span>" is no longer configured"</span>
                    </div>
                })}
                {move || {
                    let attached = attach.attached.with(|held| held.files.clone());
                    (!attached.is_empty()).then(|| view! {
                        <div class="composer-attached">
                            {attached.into_iter().enumerate().map(|(at, attachment)| view! {
                                <Attached attachment=attachment on_remove=Callback::new(move |()| {
                                    attach.attached.update(|held| held.remove(at));
                                })/>
                            }).collect_view()}
                        </div>
                    })
                }}
                <textarea
                    node_ref=field
                    aria-describedby=described
                    rows=2
                    placeholder=placeholder
                    prop:value=text
                    disabled=blocked
                    data-sk-field="true"
                    class="composer-text"
                    on:input=move |event| on_text.run(event_target_value(&event))
                    on:paste=move |event: web_sys::ClipboardEvent| {
                        let files = event.clipboard_data().and_then(|data| data.files());
                        if let Some(files) = files.filter(|files| files.length() > 0) {
                            event.prevent_default();
                            attach.read(files);
                        }
                    }
                    on:keydown=move |event| {
                        let key = event.key();
                        let breaks = (key == "Enter" && event.alt_key())
                            || (key == "j" && event.ctrl_key() && !event.alt_key() && !event.meta_key());
                        if breaks {
                            event.prevent_default();
                            let area: web_sys::HtmlTextAreaElement = event_target(&event);
                            let at = area.selection_start().ok().flatten().unwrap_or(0) as usize;
                            let to = area.selection_end().ok().flatten().unwrap_or(0) as usize;
                            let typed: Vec<u16> = area.value().encode_utf16().collect();
                            let (at, to) = (at.min(typed.len()), to.min(typed.len()));
                            let next: Vec<u16> = typed[..at].iter().copied().chain([u16::from(b'\n')]).chain(typed[to..].iter().copied()).collect();
                            area.set_value(&String::from_utf16_lossy(&next));
                            let caret = (at + 1) as u32;
                            let _ = area.set_selection_range(caret, caret);
                            on_text.run(area.value());
                        } else if key == "Enter" && !event.shift_key() && !event.ctrl_key() && !event.meta_key() && !event.is_composing() {
                            event.prevent_default();
                            on_send.run(());
                        }
                    }
                ></textarea>
                <div class="composer-bar">
                    <AttachButton attach/>
                    {children()}
                    <span class="composer-gap"></span>
                    {actions}
                </div>
            </div>
            {move || {
                let notes = notes.get();
                (!notes.is_empty()).then(|| view! {
                    <div id=note_id.clone()>
                        {notes.into_iter().map(|text| view! { <FieldNote text error=true/> }).collect_view()}
                    </div>
                })
            }}
        </div>
    }
}

/// Choose attachments through the browser's file chooser.
#[component]
fn AttachButton(attach: ComposerAttach) -> impl IntoView {
    let chooser = NodeRef::<html::Input>::new();
    view! {
        <input
            type="file"
            multiple=true
            tabindex="-1"
            aria-hidden="true"
            class="composer-file"
            node_ref=chooser
            on:change=move |event| {
                let input: web_sys::HtmlInputElement = event_target(&event);
                if let Some(files) = input.files() {
                    attach.read(files);
                }
                // The same file chosen again is chosen anew.
                input.set_value("");
            }
        />
        <Button
            label="Attach"
            variant=Variant::Chip
            size=Size::Toolbar
            icon=IconName::Attach
            icon_only=true
            on_press=move |()| {
                if let Some(chooser) = chooser.get_untracked() {
                    chooser.click();
                }
            }
        />
    }
}

/// One attachment waiting to be sent: an image as a small picture, a text by its file's
/// name, each with the way to take it off.
#[component]
fn Attached(attachment: Attachment, on_remove: Callback<()>) -> impl IntoView {
    let name = (attachment.file())
        .and_then(|file| file.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Pasted text".to_owned());
    let preview = match &attachment {
        Attachment::Image { image, .. } => {
            let canvas = NodeRef::<html::Canvas>::new();
            let format = skyhook_base::enums::NamedEnum::as_str(image.format());
            let blob = blob(image.bytes(), format);
            let tasks = crate::page::Tasks::here();
            canvas.on_load(move |canvas| {
                if let Some(blob) = blob {
                    tasks.spawn(thumbnail(canvas, blob));
                }
            });
            Some(
                view! { <canvas class="composer-attached-image" width=THUMB height=THUMB node_ref=canvas></canvas> },
            )
        }
        Attachment::Text { .. } => None,
    };
    view! {
        <span class="composer-attached-item">
            {preview}
            <span class="composer-attached-name">{name.clone()}</span>
            <Button label="Remove" variant=Variant::Ghost size=Size::Row icon=IconName::Close icon_only=true on_press=on_remove/>
        </span>
    }
}

/// The pixels a thumbnail's side holds: twice what it is drawn at, for a dense screen.
const THUMB: u32 = 48;

/// `bytes` as a blob of the page's own memory, of the media type `media`.
fn blob(bytes: &[u8], media: &str) -> Option<web_sys::Blob> {
    let array = js_sys::Uint8Array::from(bytes);
    let parts = js_sys::Array::of1(&array);
    let kind = web_sys::BlobPropertyBag::new();
    kind.set_type(media);
    web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &kind).ok()
}

/// Draw the image `blob` holds into `canvas`, filling it: decoded by the browser at the
/// thumbnail's size, however large the image, and let go once drawn.
async fn thumbnail(canvas: web_sys::HtmlCanvasElement, blob: web_sys::Blob) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let options = web_sys::ImageBitmapOptions::new();
    options.set_resize_height(THUMB);
    options.set_resize_quality(web_sys::ResizeQuality::Medium);
    let Ok(decoding) =
        window.create_image_bitmap_with_blob_and_image_bitmap_options(&blob, &options)
    else {
        return;
    };
    let Ok(bitmap) = wasm_bindgen_futures::JsFuture::from(decoding).await else {
        return;
    };
    let bitmap: web_sys::ImageBitmap = bitmap.unchecked_into();
    let drawn = canvas.get_context("2d").ok().flatten();
    if let Some(drawn) =
        drawn.map(|drawn| drawn.unchecked_into::<web_sys::CanvasRenderingContext2d>())
    {
        // Its middle, as wide as the canvas.
        let left = (f64::from(THUMB) - f64::from(bitmap.width())) / 2.0;
        let _ = drawn.draw_image_with_image_bitmap(&bitmap, left, 0.0);
    }
    bitmap.close();
}

/// A URL the page's own memory serves `bytes` at as `media`, until it is revoked.
pub fn object_url(bytes: &[u8], media: &str) -> Option<String> {
    web_sys::Url::create_object_url_with_blob(&blob(bytes, media)?).ok()
}
