//! A browser WebSocket as the frames the display client reads and writes.

use std::{
    cell::RefCell,
    future::poll_fn,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll, Waker},
};

use bytes::Bytes;
use futures_channel::{mpsc, oneshot};
use futures_util::{Sink, Stream};
use js_sys::{ArrayBuffer, Uint8Array};
use leptos::{ev, prelude::*};
use wasm_bindgen::{JsCast as _, JsValue, prelude::Closure};
use web_sys::{BinaryType, CloseEvent, Event, MessageEvent, WebSocket};

/// A page in the back/forward cache is still mounted, but must hold no viewers.
#[derive(Clone, Copy)]
pub struct Page(StoredValue<State, LocalStorage>);

enum State {
    Here(Option<Handlers>),
    Away(Option<Waker>),
}

impl Page {
    pub fn new() -> Self {
        let state = StoredValue::new_local(State::Here(None));
        // Close synchronously: the browser can freeze the page before another task runs.
        let hide = window_event_listener(ev::pagehide, move |_| state.set_value(State::Away(None)));
        let show = window_event_listener(ev::pageshow, move |_| {
            state.update_value(|state| {
                if let State::Away(waiting) = state {
                    if let Some(waiting) = waiting.take() {
                        waiting.wake();
                    }
                    *state = State::Here(None);
                }
            });
        });
        on_cleanup(move || {
            hide.remove();
            show.remove();
        });
        Self(state)
    }

    /// Only the page's one connection loop waits for it to come back.
    pub(super) async fn wait(self) {
        poll_fn(|cx| match &mut *self.0.write_value() {
            State::Away(waiting) => {
                *waiting = Some(cx.waker().clone());
                Poll::Pending
            }
            _ => Poll::Ready(()),
        })
        .await
    }
}

/// Dropping the handlers closes the socket and ends the incoming stream even if the
/// browser never delivers a close event.
struct Handlers {
    socket: WebSocket,
    _message: Closure<dyn FnMut(MessageEvent)>,
    _close: Closure<dyn FnMut(CloseEvent)>,
    _error: Closure<dyn FnMut(Event)>,
    _open: Closure<dyn FnMut(Event)>,
}

impl Drop for Handlers {
    fn drop(&mut self) {
        self.socket.set_onmessage(None);
        self.socket.set_onclose(None);
        self.socket.set_onerror(None);
        self.socket.set_onopen(None);
        let _ = self.socket.close();
    }
}

/// The frames the page sends. A browser's socket takes every frame at once and buffers
/// what the network has not taken, so the sink is always ready.
pub struct Outgoing {
    socket: WebSocket,
    page: Page,
}

impl Drop for Outgoing {
    fn drop(&mut self) {
        self.page.0.update_value(|state| {
            if let State::Here(socket) = state {
                *socket = None;
            }
        });
    }
}

impl Sink<Bytes> for Outgoing {
    type Error = JsValue;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), JsValue>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, frame: Bytes) -> Result<(), JsValue> {
        self.socket.send_with_u8_array(&frame)
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), JsValue>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), JsValue>> {
        Poll::Ready(self.socket.close())
    }
}

/// A socket to `url` once it is open, as the frames it delivers and those it sends; none
/// where it did not open, which a browser does not say why.
pub async fn open(
    page: Page,
    url: &str,
) -> Option<(impl Stream<Item = Bytes> + Unpin + use<>, Outgoing)> {
    page.wait().await;
    let socket = WebSocket::new(url).ok()?;
    socket.set_binary_type(BinaryType::Arraybuffer);
    let (frames, incoming) = mpsc::unbounded::<Bytes>();
    let (opened, open) = oneshot::channel::<bool>();
    let opened = Rc::new(RefCell::new(Some(opened)));
    let settle = |opened: &Rc<RefCell<Option<oneshot::Sender<bool>>>>, open: bool| {
        if let Some(opened) = opened.borrow_mut().take() {
            let _ = opened.send(open);
        }
    };
    let message = Closure::<dyn FnMut(MessageEvent)>::new({
        let frames = frames.clone();
        move |event: MessageEvent| {
            if let Ok(buffer) = event.data().dyn_into::<ArrayBuffer>() {
                let _ = frames.unbounded_send(Uint8Array::new(&buffer).to_vec().into());
            }
        }
    });
    // The stream ends as the socket closes, which the client reads as the connection lost.
    let close = Closure::<dyn FnMut(CloseEvent)>::new({
        let opened = opened.clone();
        move |_: CloseEvent| {
            frames.close_channel();
            settle(&opened, false);
        }
    });
    let error = Closure::<dyn FnMut(Event)>::new({
        let opened = opened.clone();
        move |_: Event| settle(&opened, false)
    });
    let open_handler = Closure::<dyn FnMut(Event)>::new(move |_: Event| settle(&opened, true));
    socket.set_onmessage(Some(message.as_ref().unchecked_ref()));
    socket.set_onclose(Some(close.as_ref().unchecked_ref()));
    socket.set_onerror(Some(error.as_ref().unchecked_ref()));
    socket.set_onopen(Some(open_handler.as_ref().unchecked_ref()));
    page.0.set_value(State::Here(Some(Handlers {
        socket: socket.clone(),
        _message: message,
        _close: close,
        _error: error,
        _open: open_handler,
    })));
    let outgoing = Outgoing { socket, page };
    match open.await {
        Ok(true) => Some((incoming, outgoing)),
        _ => None,
    }
}
